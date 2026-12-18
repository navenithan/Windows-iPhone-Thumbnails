//! Single-frame Annex-B HEVC decoding via Windows Media Foundation `IMFTransform`
//! and high-level `.HEIC` thumbnail decoding.
//!
//! # How Single-Frame Decoding Works on an `IMFTransform`
//! Video decoder MFTs are designed for continuous streams, so decoding one still
//! frame (a thumbnail, a grid tile, or a `.MOV` keyframe) follows a 4-step cycle:
//! 1. Copy the Annex-B bytes into an `IMFSample` and call `ProcessInput`.
//! 2. Send `MFT_MESSAGE_COMMAND_DRAIN` so the MFT flushes its decoded picture immediately.
//! 3. Loop `ProcessOutput` — handling `MF_E_TRANSFORM_STREAM_CHANGE` by renegotiating
//!    NV12 stride/dimensions — until a frame arrives and `NEED_MORE_INPUT` ends the drain.
//! 4. Call [`HevcMft::flush`] so the same MFT instance is clean for the next tile/frame.
//!
//! RAII lock guards (`WriteBufferLock` and `ReadNv12Lock`) ensure every COM
//! `Lock` / `Lock2D` call is deterministically paired with `Unlock` / `Unlock2D`.

use std::io::{Read, Seek};
use std::mem::ManuallyDrop;
use std::ptr;

use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFMediaBuffer, IMFSample, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MFCreateMemoryBuffer, MFCreateSample,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
};
use windows::core::{Error as WinError, Interface};

use crate::color::{
    ColorMatrix, HdrTransfer, apply_transforms, crop_bgra, estimate_nv12_mean_luma, nv12_to_bgra,
    nv12_to_bgra_scaled,
};
use crate::mft::{DEFAULT_PROBE_HEIGHT, DEFAULT_PROBE_WIDTH, HevcMft, MfSession};
use crate::{BgraImage, DecodeError, Result};

/// Maximum `ProcessOutput` iterations per single-frame drain to prevent infinite loops.
const MAX_DRAIN_ITERATIONS: usize = 64;

/// Wraps a `windows::core::Error` into [`DecodeError::MediaFoundation`] with a static context label.
fn mf_err(context: &'static str, err: &WinError) -> DecodeError {
    DecodeError::MediaFoundation {
        hresult: err.code().0,
        context,
    }
}

/// RAII write-lock guard for copying bytes into an `IMFMediaBuffer`.
///
/// Pairs `IMFMediaBuffer::Lock` on construction with `IMFMediaBuffer::Unlock` in `Drop`,
/// guaranteeing the buffer is never left locked on early `?` returns.
struct WriteBufferLock<'a> {
    buffer: &'a IMFMediaBuffer,
    ptr: *mut u8,
    max_len: usize,
}

impl<'a> WriteBufferLock<'a> {
    /// Locks `buffer` for writing and validates that a non-null pointer was returned.
    fn lock(buffer: &'a IMFMediaBuffer) -> Result<Self> {
        let mut ptr: *mut u8 = ptr::null_mut();
        let mut max_len: u32 = 0;
        // SAFETY: `Lock` returns a writable pointer valid for `max_len` bytes until `Unlock`.
        unsafe { buffer.Lock(&mut ptr, Some(&mut max_len), None) }
            .map_err(|err| mf_err("IMFMediaBuffer::Lock", &err))?;

        if ptr.is_null() {
            // SAFETY: Unlock if a broken buffer returned null without an error HRESULT.
            unsafe {
                let _ = buffer.Unlock();
            }
            return Err(DecodeError::InvalidBuffer("IMFMediaBuffer::Lock returned null"));
        }

        let max_len = usize::try_from(max_len)
            .map_err(|_| DecodeError::InvalidBuffer("buffer max_len exceeded usize"))?;
        Ok(Self {
            buffer,
            ptr,
            max_len,
        })
    }

    /// Exposes the locked writable buffer as a mutable byte slice (`&mut [u8]`).
    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` is exclusively locked for `self.max_len` bytes until `Drop`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.max_len) }
    }
}

impl Drop for WriteBufferLock<'_> {
    fn drop(&mut self) {
        // SAFETY: Paired 1-for-1 with `IMFMediaBuffer::Lock`.
        unsafe {
            let _ = self.buffer.Unlock();
        }
    }
}

/// RAII read lock over a decoded NV12 output buffer, preferring `IMF2DBuffer::Lock2D`
/// when available and falling back to linear `IMFMediaBuffer::Lock`.
///
/// Using `Lock2D` avoids an extra internal surface copy on GPU-backed MFTs and
/// provides the exact hardware row `pitch` directly.
enum ReadNv12Lock<'a> {
    Buffer2D {
        buf2d: IMF2DBuffer,
        scanline0: *mut u8,
        pitch: usize,
        total_bytes: usize,
    },
    Linear {
        buffer: &'a IMFMediaBuffer,
        ptr: *mut u8,
        len: usize,
        stride: usize,
    },
}

impl<'a> ReadNv12Lock<'a> {
    /// Acquires a read lock on `buffer`, trying `IMF2DBuffer::Lock2D` first before
    /// falling back to `IMFMediaBuffer::Lock` with `default_stride`.
    fn lock(buffer: &'a IMFMediaBuffer, height: u32, default_stride: u32) -> Result<Self> {
        let h = usize::try_from(height)
            .map_err(|_| DecodeError::InvalidBuffer("height exceeded usize"))?;
        let total_rows = h.saturating_add(h.div_ceil(2));

        // Prefer `IMF2DBuffer::Lock2D` if the MFT's output buffer implements it.
        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
            let mut scanline0: *mut u8 = ptr::null_mut();
            let mut pitch_i32: i32 = 0;
            // SAFETY: `Lock2D` returns top-left pointer and row pitch, balanced by `Unlock2D` in `Drop`.
            if unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch_i32) }.is_ok() {
                if !scanline0.is_null() && pitch_i32 > 0 {
                    let pitch = usize::try_from(pitch_i32)
                        .map_err(|_| DecodeError::InvalidBuffer("2D pitch exceeded usize"))?;
                    let total_bytes = pitch
                        .checked_mul(total_rows)
                        .ok_or(DecodeError::InvalidBuffer("2D buffer size overflow"))?;
                    return Ok(Self::Buffer2D {
                        buf2d,
                        scanline0,
                        pitch,
                        total_bytes,
                    });
                }
                // SAFETY: Unlock immediately if `Lock2D` returned an unusable pitch/null pointer.
                unsafe {
                    let _ = buf2d.Unlock2D();
                }
            }
        }

        // Standard contiguous `IMFMediaBuffer::Lock` path.
        let mut ptr: *mut u8 = ptr::null_mut();
        let mut max_len: u32 = 0;
        let mut cur_len: u32 = 0;
        // SAFETY: `Lock` returns a readable pointer valid for `cur_len <= max_len` bytes until `Drop`.
        unsafe { buffer.Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len)) }
            .map_err(|err| mf_err("IMFMediaBuffer::Lock(output)", &err))?;

        if ptr.is_null() {
            // SAFETY: Paired with `Lock`.
            unsafe {
                let _ = buffer.Unlock();
            }
            return Err(DecodeError::InvalidBuffer("output buffer Lock returned null"));
        }

        let len = usize::try_from(cur_len.min(max_len))
            .map_err(|_| DecodeError::InvalidBuffer("output cur_len exceeded usize"))?;
        let stride = usize::try_from(default_stride)
            .map_err(|_| DecodeError::InvalidBuffer("output stride exceeded usize"))?;

        Ok(Self::Linear {
            buffer,
            ptr,
            len,
            stride,
        })
    }

    /// Splits the locked NV12 buffer into borrowed `(y_plane, y_stride, uv_plane, uv_stride)`.
    ///
    /// # Errors
    /// Returns [`DecodeError::InvalidBuffer`] if the buffer is shorter than `stride * height`.
    fn planes(&self, height: u32) -> Result<(&[u8], usize, &[u8], usize)> {
        let h = usize::try_from(height)
            .map_err(|_| DecodeError::InvalidBuffer("height exceeded usize"))?;
        let (all_bytes, stride) = match self {
            Self::Buffer2D {
                scanline0,
                pitch,
                total_bytes,
                ..
            } => {
                // SAFETY: `scanline0` is locked via `Lock2D` for `total_bytes` until `Drop`.
                let slice = unsafe { std::slice::from_raw_parts(*scanline0, *total_bytes) };
                (slice, *pitch)
            }
            Self::Linear {
                ptr, len, stride, ..
            } => {
                // SAFETY: `ptr` is locked via `Lock` for `len` bytes until `Drop`.
                let slice = unsafe { std::slice::from_raw_parts(*ptr, *len) };
                (slice, *stride)
            }
        };

        let y_bytes = stride
            .checked_mul(h)
            .ok_or(DecodeError::InvalidBuffer("NV12 Y plane offset overflow"))?;
        let y_plane = all_bytes
            .get(..y_bytes)
            .ok_or(DecodeError::InvalidBuffer("NV12 buffer shorter than Y plane"))?;
        let uv_plane = all_bytes
            .get(y_bytes..)
            .ok_or(DecodeError::InvalidBuffer("NV12 buffer missing UV plane"))?;

        Ok((y_plane, stride, uv_plane, stride))
    }
}

impl Drop for ReadNv12Lock<'_> {
    fn drop(&mut self) {
        match self {
            Self::Buffer2D { buf2d, .. } => {
                // SAFETY: Paired 1-for-1 with `IMF2DBuffer::Lock2D`.
                unsafe {
                    let _ = buf2d.Unlock2D();
                }
            }
            Self::Linear { buffer, .. } => {
                // SAFETY: Paired 1-for-1 with `IMFMediaBuffer::Lock`.
                unsafe {
                    let _ = buffer.Unlock();
                }
            }
        }
    }
}

impl HevcMft {
    /// Decodes a single complete Annex-B HEVC frame into a full-resolution 32-bit [`BgraImage`].
    ///
    /// Runs `ProcessInput` -> `MFT_MESSAGE_COMMAND_DRAIN` -> `ProcessOutput`
    /// (handling `MF_E_TRANSFORM_STREAM_CHANGE` automatically), converts NV12 -> BGRA
    /// via [`nv12_to_bgra`], and flushes the MFT cleanly before returning so it can be
    /// reused across tiles or keyframes.
    ///
    /// # Arguments
    /// * `annex_b` - Complete Annex-B `.h265` frame (`00 00 00 01` VPS + SPS + PPS + IDR slice).
    /// * `matrix` - YCbCr color matrix ([`ColorMatrix::Bt601Full`] for `.HEIC` photos).
    ///
    /// # Returns
    /// Decoded, full-resolution 32-bit [`BgraImage`] (pre-crop, pre-rotation).
    ///
    /// # Errors
    /// * [`DecodeError::InvalidBuffer`] if `annex_b` is empty or the MFT drains with no output.
    /// * [`DecodeError::MediaFoundation`] if any `IMFTransform` call fails.
    pub fn decode_annex_b(&mut self, annex_b: &[u8], matrix: ColorMatrix) -> Result<BgraImage> {
        self.decode_annex_b_with(annex_b, |w, h, y, ys, uv, uvs| {
            nv12_to_bgra(w, h, y, ys, uv, uvs, matrix)
        })
    }

    /// Decodes a single complete Annex-B HEVC frame and directly downscales the NV12
    /// output into a 32-bit [`BgraImage`] fitting within `max_edge x max_edge`.
    ///
    /// Used by the `.MOV` thumbnail fast path to skip allocating a full-res 4K BGRA
    /// buffer, while also estimating sparse mean luma (`0..=255`) for black fade-in detection.
    ///
    /// # Arguments
    /// * `annex_b` - Complete Annex-B `.h265` keyframe (with VPS/SPS/PPS prepended).
    /// * `matrix` - YCbCr color matrix inferred from container metadata.
    /// * `hdr_transfer` - HDR-to-SDR tone-mapping curve ([`HdrTransfer`]).
    /// * `max_edge` - Maximum output thumbnail edge in pixels (`0` keeps full resolution).
    ///
    /// # Returns
    /// Tuple `(image, mean_luma)` where `mean_luma` is in `0..=255`.
    ///
    /// # Errors
    /// Same failure modes as [`HevcMft::decode_annex_b`].
    pub fn decode_annex_b_scaled(
        &mut self,
        annex_b: &[u8],
        matrix: ColorMatrix,
        hdr_transfer: HdrTransfer,
        max_edge: u32,
    ) -> Result<(BgraImage, u8)> {
        self.decode_annex_b_with(annex_b, |w, h, y, ys, uv, uvs| {
            let mean_luma = estimate_nv12_mean_luma(w, h, y, ys);
            let img = nv12_to_bgra_scaled(w, h, y, ys, uv, uvs, matrix, hdr_transfer, max_edge)?;
            Ok((img, mean_luma))
        })
    }

    /// Shared generic drain loop parameterized by a caller-provided NV12 conversion closure
    /// (similar to passing a Java functional interface `Function<Nv12Frame, T>`).
    ///
    /// Uses `ManuallyDrop` on `MFT_OUTPUT_DATA_BUFFER`'s COM fields (`pSample`, `pEvents`)
    /// and unconditionally calls `ManuallyDrop::take` after `ProcessOutput` so COM refcounts
    /// never leak even if `ProcessOutput` returns an error.
    fn decode_annex_b_with<T, F>(&mut self, annex_b: &[u8], mut convert: F) -> Result<T>
    where
        F: FnMut(u32, u32, &[u8], usize, &[u8], usize) -> Result<T>,
    {
        if annex_b.is_empty() {
            return Err(DecodeError::InvalidBuffer("Annex-B input buffer is empty"));
        }

        let in_sample = create_input_sample(annex_b)?;

        // SAFETY: Submitting complete Annex-B frame sample on stream 0.
        unsafe { self.raw_transform().ProcessInput(0, &in_sample, 0) }
            .map_err(|err| mf_err("IMFTransform::ProcessInput", &err))?;

        // SAFETY: Draining the single still frame out of the decoder pipeline.
        unsafe {
            self.raw_transform()
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
        }
        .map_err(|err| mf_err("IMFTransform::ProcessMessage(COMMAND_DRAIN)", &err))?;

        let mut decoded: Option<T> = None;

        for _ in 0..MAX_DRAIN_ITERATIONS {
            let caller_sample = prepare_output_sample(self)?;
            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(caller_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status: u32 = 0;

            // SAFETY: Single-element `MFT_OUTPUT_DATA_BUFFER` array for output stream 0.
            let res = unsafe {
                self.raw_transform().ProcessOutput(
                    0,
                    std::slice::from_mut(&mut out_buf),
                    &mut status,
                )
            };

            // SAFETY: Always take ownership of `pSample` and `pEvents` so COM refs drop cleanly.
            let out_sample = unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
            let _out_events = unsafe { ManuallyDrop::take(&mut out_buf.pEvents) };

            match res {
                Ok(()) => {
                    let sample = out_sample.ok_or(DecodeError::InvalidBuffer(
                        "ProcessOutput returned S_OK without an output sample",
                    ))?;
                    if decoded.is_none() {
                        decoded = Some(sample_with_nv12(
                            &sample,
                            self.frame_width(),
                            self.frame_height(),
                            self.output_stride(),
                            &mut convert,
                        )?);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.renegotiate_nv12_output()?;
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    break;
                }
                Err(err) => {
                    let _ = self.flush();
                    return Err(mf_err("IMFTransform::ProcessOutput", &err));
                }
            }
        }

        // Flush so this MFT instance is ready for the next independent still frame or tile.
        let _ = self.flush();

        decoded.ok_or(DecodeError::InvalidBuffer(
            "HEVC MFT drained without producing a decoded frame",
        ))
    }
}

/// Allocates a Media Foundation `IMFSample` + linear `IMFMediaBuffer` and copies
/// `annex_b` into it for `IMFTransform::ProcessInput`.
fn create_input_sample(annex_b: &[u8]) -> Result<IMFSample> {
    let len_u32 = u32::try_from(annex_b.len())
        .map_err(|_| DecodeError::InvalidBuffer("Annex-B input exceeds u32::MAX"))?;

    // SAFETY: Standard Media Foundation sample + linear memory buffer allocation.
    let sample = unsafe { MFCreateSample() }.map_err(|err| mf_err("MFCreateSample", &err))?;
    let buffer = unsafe { MFCreateMemoryBuffer(len_u32) }
        .map_err(|err| mf_err("MFCreateMemoryBuffer", &err))?;

    {
        let mut lock = WriteBufferLock::lock(&buffer)?;
        let dst = lock
            .as_mut_slice()
            .get_mut(..annex_b.len())
            .ok_or(DecodeError::InvalidBuffer(
                "allocated input buffer smaller than Annex-B slice",
            ))?;
        dst.copy_from_slice(annex_b);
    }

    // SAFETY: `len_u32` matches copied bytes; attaches buffer to sample.
    unsafe {
        buffer
            .SetCurrentLength(len_u32)
            .map_err(|err| mf_err("IMFMediaBuffer::SetCurrentLength", &err))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|err| mf_err("IMFSample::AddBuffer", &err))?;
    }

    Ok(sample)
}

/// Queries `GetOutputStreamInfo` to determine whether the MFT allocates its own output
/// samples (`Ok(None)`) or requires the caller to supply a pre-allocated `IMFSample` (`Ok(Some(_))`).
fn prepare_output_sample(mft: &HevcMft) -> Result<Option<IMFSample>> {
    // SAFETY: Querying stream 0 output requirements to know if caller must allocate sample.
    let info = unsafe { mft.raw_transform().GetOutputStreamInfo(0) }
        .map_err(|err| mf_err("IMFTransform::GetOutputStreamInfo", &err))?;

    let provides_flags = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
    if (info.dwFlags & provides_flags) != 0 {
        return Ok(None);
    }

    let fallback_bytes = mft
        .output_stride()
        .saturating_mul(mft.frame_height().saturating_add(mft.frame_height().div_ceil(2)));
    let alloc_bytes = info.cbSize.max(fallback_bytes).max(16);

    // SAFETY: Caller-allocated output sample for MFTs that do not provide their own samples.
    let sample = unsafe { MFCreateSample() }.map_err(|err| mf_err("MFCreateSample(out)", &err))?;
    let buffer = unsafe { MFCreateMemoryBuffer(alloc_bytes) }
        .map_err(|err| mf_err("MFCreateMemoryBuffer(out)", &err))?;
    unsafe { sample.AddBuffer(&buffer) }
        .map_err(|err| mf_err("IMFSample::AddBuffer(out)", &err))?;

    Ok(Some(sample))
}

/// Flattens an output `IMFSample` to a contiguous buffer, acquires a [`ReadNv12Lock`],
/// extracts Y/UV planes, and invokes `convert` while the buffer remains safely locked.
fn sample_with_nv12<T, F>(
    sample: &IMFSample,
    width: u32,
    height: u32,
    default_stride: u32,
    convert: &mut F,
) -> Result<T>
where
    F: FnMut(u32, u32, &[u8], usize, &[u8], usize) -> Result<T>,
{
    // SAFETY: Flattens output sample into a single contiguous `IMFMediaBuffer`.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|err| mf_err("IMFSample::ConvertToContiguousBuffer", &err))?;
    let lock = ReadNv12Lock::lock(&buffer, height, default_stride)?;
    let (y_plane, y_stride, uv_plane, uv_stride) = lock.planes(height)?;
    convert(width, height, y_plane, y_stride, uv_plane, uv_stride)
}

/// Decodes the embedded `.HEIC` thumbnail (`thmb`) into an upright, cropped 32-bit [`BgraImage`].
///
/// Convenience entry point that parses container metadata and calls
/// [`decode_heic_thumbnail_from_parsed`]. For Explorer thumbnails, prefer this fast
/// path first and only fall back to [`crate::decode_heic_full_from_parsed`] if the
/// `.HEIC` file has no embedded `thmb` item.
///
/// # Arguments
/// * `reader` - Seekable stream containing a `.HEIC` file.
///
/// # Returns
/// Upright, `ispe`-cropped 32-bit [`BgraImage`] of the embedded thumbnail.
///
/// # Errors
/// * [`DecodeError::Heif`] if parsing fails or no `thmb` item exists.
/// * [`DecodeError::NoHevcMftFound`] / [`DecodeError::MediaFoundation`] if HEVC decoding fails.
pub fn decode_heic_thumbnail<R: Read + Seek>(reader: &mut R) -> Result<BgraImage> {
    let parsed = heif_parser::parse_heic(reader)?;
    decode_heic_thumbnail_from_parsed(reader, &parsed)
}

/// Decodes the embedded `.HEIC` thumbnail using already-parsed container metadata.
///
/// Avoids parsing the ISO-BMFF box tree twice when the caller (`shell-ext`) inspects
/// `parsed` first to check dimensions or fall back to full-res decode.
///
/// # Arguments
/// * `reader` - Seekable stream backing `parsed`.
/// * `parsed` - Container metadata produced by `heif_parser::parse_heic`.
///
/// # Returns
/// Upright, `ispe`-cropped 32-bit [`BgraImage`] with all `irot`/`imir` transforms applied.
///
/// # Errors
/// Propagates [`DecodeError::Heif`], [`DecodeError::NoHevcMftFound`],
/// [`DecodeError::MediaFoundation`], or [`DecodeError::InvalidBuffer`].
pub fn decode_heic_thumbnail_from_parsed<R: Read + Seek>(
    reader: &mut R,
    parsed: &heif_parser::ParsedHeic,
) -> Result<BgraImage> {
    let annex_b = parsed.extract_thumbnail_annex_b(reader)?;
    let thumb_props = parsed.thumbnail_properties();
    let (init_w, init_h) = thumb_props
        .and_then(|p| p.ispe)
        .map_or((DEFAULT_PROBE_WIDTH, DEFAULT_PROBE_HEIGHT), |d| {
            (d.width, d.height)
        });

    let session = MfSession::startup()?;
    let mut mft = HevcMft::create(&session, init_w, init_h)?;
    let mut image = mft.decode_annex_b(&annex_b, ColorMatrix::Bt601Full)?;

    if let Some(ispe) = thumb_props.and_then(|p| p.ispe)
        && (image.width() > ispe.width || image.height() > ispe.height)
    {
        image = crop_bgra(image, ispe.width, ispe.height)?;
    }

    if let Some(props) = thumb_props
        && !props.transforms.is_empty()
    {
        image = apply_transforms(image, &props.transforms)?;
    }

    Ok(image)
}
