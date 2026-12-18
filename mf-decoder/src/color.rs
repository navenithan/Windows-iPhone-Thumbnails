//! Pure-Rust NV12 (YUV 4:2:0) -> 32-bit BGRA color conversion, HDR tone-mapping,
//! cropping, scaling, and cache-tiled `irot`/`imir` orientation transforms.
//!
//! # Why This Module Exists
//! Media Foundation's HEVC decoder outputs semi-planar NV12 frames (full-res Y
//! luma plane followed by half-width/half-height interleaved UV chroma plane),
//! whereas Windows Explorer / WIC requires upright 32-bit BGRA (`[B, G, R, A]`).
//! Keeping all pixel math in pure, zero-`unsafe`, panic-free Rust avoids GPU/D3D
//! overhead in `dllhost.exe` while remaining fast via Q8 fixed-point integer math
//! and 32x32 cache-blocked rotations.

use heif_parser::{MirrorAxis, Rotation, TransformOp};

use crate::{BgraImage, DecodeError, MAX_IMAGE_EDGE, Result};

/// YCbCr-to-RGB color matrix and luma/chroma range selection.
///
/// iPhone `.HEIC` still photos use [`ColorMatrix::Bt601Full`]; iPhone `.MOV` videos
/// typically use [`ColorMatrix::Bt709Limited`] (SDR) or [`ColorMatrix::Bt2020Limited`] (HDR).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorMatrix {
    /// Full-range BT.601 (`Y/UV: 0..=255`; standard JPEG and Apple iPhone `.HEIC` still-image YCbCr).
    #[default]
    Bt601Full,
    /// Studio/limited-range BT.601 (`Y: 16..=235, UV: 16..=240`).
    Bt601Limited,
    /// Full-range BT.709 (`Y: 0..=255`).
    Bt709Full,
    /// Studio/limited-range BT.709 (standard HD video).
    Bt709Limited,
    /// Studio/limited-range BT.2020 (4K / iPhone HDR video).
    Bt2020Limited,
}

/// Transfer function used for optional HDR -> SDR thumbnail tone-mapping.
///
/// Without tone-mapping, 10-bit HLG/PQ iPhone HDR videos look washed out or overly
/// dark when rendered as 8-bit sRGB thumbnails in Windows Explorer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HdrTransfer {
    /// Standard Dynamic Range (pass-through, no tone-mapping LUT).
    #[default]
    Sdr,
    /// ARIB STD-B67 Hybrid Log-Gamma (iPhone 12+ Dolby Vision Profile 8.4).
    Hlg,
    /// SMPTE ST 2084 Perceptual Quantizer (HDR10).
    Pq,
}

/// Fixed-point (`Q8`, scaled by 256) YCbCr -> RGB conversion coefficients.
#[derive(Clone, Copy)]
struct YuvCoeffs {
    y_offset: i32,
    cy: i32,
    cr_v: i32,
    cg_u: i32,
    cg_v: i32,
    cb_u: i32,
}

impl ColorMatrix {
    /// Returns the Q8 (`* 256`) integer matrix coefficients for this color space.
    #[inline]
    const fn coeffs(self) -> YuvCoeffs {
        match self {
            // R = Y + 1.402*V; G = Y - 0.344136*U - 0.714136*V; B = Y + 1.772*U
            Self::Bt601Full => YuvCoeffs {
                y_offset: 0,
                cy: 256,
                cr_v: 359,  // 1.402 * 256
                cg_u: -88,  // -0.344136 * 256
                cg_v: -183, // -0.714136 * 256
                cb_u: 454,  // 1.772 * 256
            },
            // Studio-range BT.601 (Y: 16..235, UV: 16..240)
            Self::Bt601Limited => YuvCoeffs {
                y_offset: 16,
                cy: 298,    // 1.16438 * 256
                cr_v: 409,  // 1.59603 * 256
                cg_u: -100, // -0.39176 * 256
                cg_v: -208, // -0.81297 * 256
                cb_u: 516,  // 2.01723 * 256
            },
            // Full-range BT.709 (HD full-swing video)
            Self::Bt709Full => YuvCoeffs {
                y_offset: 0,
                cy: 256,
                cr_v: 403,  // 1.5748 * 256
                cg_u: -48,  // -0.187324 * 256
                cg_v: -120, // -0.468124 * 256
                cb_u: 475,  // 1.8556 * 256
            },
            // Studio-range BT.709 (HD video)
            Self::Bt709Limited => YuvCoeffs {
                y_offset: 16,
                cy: 298,    // 1.16438 * 256
                cr_v: 459,  // 1.79274 * 256
                cg_u: -55,  // -0.21325 * 256
                cg_v: -136, // -0.53291 * 256
                cb_u: 541,  // 2.11240 * 256
            },
            // Studio-range BT.2020 (UHD / HDR video)
            Self::Bt2020Limited => YuvCoeffs {
                y_offset: 16,
                cy: 298,    // 1.16438 * 256
                cr_v: 430,  // 1.67867 * 256
                cg_u: -48,  // -0.18733 * 256
                cg_v: -167, // -0.65042 * 256
                cb_u: 548,  // 2.14177 * 256
            },
        }
    }
}

/// Converts a single NV12 frame (Y plane followed by interleaved UV plane)
/// into a tightly packed 32-bit [`BgraImage`] using Q8 fixed-point integer math.
///
/// Processes two horizontal pixels per shared `(U, V)` chroma sample (4:2:0) using
/// `as_chunks`, eliminating per-pixel bounds checks in the inner loop while remaining
/// 100% safe Rust. Alpha is always set to `255` (opaque).
///
/// # Arguments
/// * `width` - Frame width in pixels (`1..=MAX_IMAGE_EDGE`).
/// * `height` - Frame height in pixels (`1..=MAX_IMAGE_EDGE`).
/// * `y_plane` - Borrowed luma plane slice (at least `(height - 1) * y_stride + width` bytes).
/// * `y_stride` - Byte distance between consecutive luma rows (`>= width`, may include padding).
/// * `uv_plane` - Borrowed interleaved `[U, V, U, V, ...]` chroma plane slice.
/// * `uv_stride` - Byte distance between consecutive chroma rows (`>= ceil(width / 2) * 2`).
/// * `matrix` - YCbCr color matrix and nominal range ([`ColorMatrix`]).
///
/// # Returns
/// Tightly packed `width x height` 32-bit [`BgraImage`].
///
/// # Errors
/// * [`DecodeError::InvalidBuffer`] if dimensions are zero, strides are too small,
///   or either plane slice is shorter than required.
/// * [`DecodeError::DimensionsExceeded`] if dimensions exceed [`MAX_IMAGE_EDGE`].
pub fn nv12_to_bgra(
    width: u32,
    height: u32,
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    matrix: ColorMatrix,
) -> Result<BgraImage> {
    if width == 0 || height == 0 {
        return Err(DecodeError::InvalidBuffer(
            "NV12 frame width and height must be non-zero",
        ));
    }
    if width > MAX_IMAGE_EDGE || height > MAX_IMAGE_EDGE {
        return Err(DecodeError::DimensionsExceeded {
            width,
            height,
            max_edge: MAX_IMAGE_EDGE,
        });
    }

    let w = usize::try_from(width).map_err(|_| DecodeError::InvalidBuffer("width exceeds usize"))?;
    let h =
        usize::try_from(height).map_err(|_| DecodeError::InvalidBuffer("height exceeds usize"))?;

    let uv_rows = h.div_ceil(2);
    let min_uv_stride = w.div_ceil(2).saturating_mul(2);

    if y_stride < w {
        return Err(DecodeError::InvalidBuffer("NV12 Y stride is smaller than width"));
    }
    if uv_stride < min_uv_stride {
        return Err(DecodeError::InvalidBuffer(
            "NV12 UV stride is smaller than chroma row width",
        ));
    }

    let min_y_len = h
        .saturating_sub(1)
        .checked_mul(y_stride)
        .and_then(|n| n.checked_add(w))
        .ok_or(DecodeError::InvalidBuffer("NV12 Y plane length overflow"))?;
    let min_uv_len = uv_rows
        .saturating_sub(1)
        .checked_mul(uv_stride)
        .and_then(|n| n.checked_add(min_uv_stride))
        .ok_or(DecodeError::InvalidBuffer("NV12 UV plane length overflow"))?;

    if y_plane.len() < min_y_len {
        return Err(DecodeError::InvalidBuffer("NV12 Y plane buffer too small"));
    }
    if uv_plane.len() < min_uv_len {
        return Err(DecodeError::InvalidBuffer("NV12 UV plane buffer too small"));
    }

    let out_bytes = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or(DecodeError::DimensionsExceeded {
            width,
            height,
            max_edge: MAX_IMAGE_EDGE,
        })?;
    let mut bgra = vec![0u8; out_bytes];
    let c = matrix.coeffs();

    for y in 0..h {
        let y_row_start = y.saturating_mul(y_stride);
        let y_row = y_plane
            .get(y_row_start..y_row_start.saturating_add(w))
            .ok_or(DecodeError::InvalidBuffer("NV12 Y row out of bounds"))?;

        let uv_row_start = (y / 2).saturating_mul(uv_stride);
        let uv_row = uv_plane
            .get(uv_row_start..uv_row_start.saturating_add(min_uv_stride))
            .ok_or(DecodeError::InvalidBuffer("NV12 UV row out of bounds"))?;

        let dst_row_start = y.saturating_mul(w).saturating_mul(4);
        let dst_row = bgra
            .get_mut(dst_row_start..dst_row_start.saturating_add(w.saturating_mul(4)))
            .ok_or(DecodeError::InvalidBuffer("BGRA destination row out of bounds"))?;

        let (y_pairs, y_rem) = y_row.as_chunks::<2>();
        let (uv_pairs, _) = uv_row.as_chunks::<2>();
        let (dst_pairs, dst_rem) = dst_row.as_chunks_mut::<8>();

        // Hot path: process 2 horizontal pixels per shared (U, V) sample using Q8 integer math.
        for ((dst_pair, &[y0, y1]), &[u_raw, v_raw]) in dst_pairs
            .iter_mut()
            .zip(y_pairs.iter())
            .zip(uv_pairs.iter())
        {
            let u = i32::from(u_raw) - 128;
            let v = i32::from(v_raw) - 128;

            let r_delta = c.cr_v * v + 128;
            let g_delta = c.cg_u * u + c.cg_v * v + 128;
            let b_delta = c.cb_u * u + 128;

            let y0_scaled = (i32::from(y0) - c.y_offset).max(0) * c.cy;
            let y1_scaled = (i32::from(y1) - c.y_offset).max(0) * c.cy;

            *dst_pair = [
                clamp_q8(y0_scaled + b_delta),
                clamp_q8(y0_scaled + g_delta),
                clamp_q8(y0_scaled + r_delta),
                255,
                clamp_q8(y1_scaled + b_delta),
                clamp_q8(y1_scaled + g_delta),
                clamp_q8(y1_scaled + r_delta),
                255,
            ];
        }

        // Trailing odd pixel if width is odd.
        if let (Some(&y_last), Some(dst_last), Some(&[u_raw, v_raw])) = (
            y_rem.first(),
            dst_rem.get_mut(..4),
            uv_pairs.get(y_pairs.len()),
        ) {
            let u = i32::from(u_raw) - 128;
            let v = i32::from(v_raw) - 128;
            let y_scaled = (i32::from(y_last) - c.y_offset).max(0) * c.cy;
            let px = [
                clamp_q8(y_scaled + c.cb_u * u + 128),
                clamp_q8(y_scaled + c.cg_u * u + c.cg_v * v + 128),
                clamp_q8(y_scaled + c.cr_v * v + 128),
                255,
            ];
            dst_last.copy_from_slice(&px);
        }
    }

    BgraImage::try_new(width, height, bgra)
}

/// Shifts a Q8 (`* 256`) fixed-point color value right by 8 bits and clamps to `0..=255`.
#[inline]
fn clamp_q8(val: i32) -> u8 {
    (val >> 8).clamp(0, 255) as u8
}

/// Crops a [`BgraImage`] from the top-left corner `(0, 0)` to `target_width x target_height`.
///
/// HEVC encodes in macroblock/CTU multiples (e.g., 16px or 64px), so decoded frames
/// often include right/bottom padding beyond the container's `ispe` display dimensions.
/// If `image` already matches the target dimensions, it is returned unchanged with zero copies.
///
/// # Arguments
/// * `image` - Owned source [`BgraImage`] to crop.
/// * `target_width` - Desired output width in pixels (`1..=image.width()`).
/// * `target_height` - Desired output height in pixels (`1..=image.height()`).
///
/// # Returns
/// Cropped `target_width x target_height` [`BgraImage`].
///
/// # Errors
/// Returns [`DecodeError::InvalidBuffer`] if target dimensions are zero or larger than `image`.
pub fn crop_bgra(image: BgraImage, target_width: u32, target_height: u32) -> Result<BgraImage> {
    if image.width() == target_width && image.height() == target_height {
        return Ok(image);
    }
    if target_width == 0 || target_height == 0 {
        return Err(DecodeError::InvalidBuffer(
            "crop dimensions must be non-zero",
        ));
    }
    if target_width > image.width() || target_height > image.height() {
        return Err(DecodeError::InvalidBuffer(
            "crop dimensions exceed decoded image size",
        ));
    }

    let src_stride = usize::try_from(image.stride())
        .map_err(|_| DecodeError::InvalidBuffer("src stride exceeds usize"))?;
    let dst_w = usize::try_from(target_width)
        .map_err(|_| DecodeError::InvalidBuffer("crop width exceeds usize"))?;
    let dst_h = usize::try_from(target_height)
        .map_err(|_| DecodeError::InvalidBuffer("crop height exceeds usize"))?;
    let dst_row_bytes = dst_w
        .checked_mul(4)
        .ok_or(DecodeError::InvalidBuffer("crop row bytes overflow"))?;

    let mut out = vec![0u8; dst_row_bytes.saturating_mul(dst_h)];
    let src_pixels = image.pixels();

    for row in 0..dst_h {
        let src_start = row.saturating_mul(src_stride);
        let dst_start = row.saturating_mul(dst_row_bytes);
        let src_row = src_pixels
            .get(src_start..src_start.saturating_add(dst_row_bytes))
            .ok_or(DecodeError::InvalidBuffer("crop source row out of bounds"))?;
        let dst_row = out
            .get_mut(dst_start..dst_start.saturating_add(dst_row_bytes))
            .ok_or(DecodeError::InvalidBuffer("crop destination row out of bounds"))?;
        dst_row.copy_from_slice(src_row);
    }

    BgraImage::try_new(target_width, target_height, out)
}

/// Applies an ordered sequence of HEIF geometric transforms (`irot`, `imir`) to a [`BgraImage`].
///
/// Applies each [`TransformOp`] in exact `ipma` order (rotation and mirroring do not commute).
///
/// # Arguments
/// * `image` - Owned source [`BgraImage`].
/// * `transforms` - Slice of ordered [`TransformOp`] operations from `ItemProperties::transforms`.
///
/// # Returns
/// Transformed, upright [`BgraImage`].
///
/// # Errors
/// Propagates [`DecodeError`] if any rotation or mirror step fails validation.
pub fn apply_transforms(mut image: BgraImage, transforms: &[TransformOp]) -> Result<BgraImage> {
    for &op in transforms {
        image = match op {
            TransformOp::Rotate(rot) => rotate_bgra(image, rot)?,
            TransformOp::Mirror(axis) => mirror_bgra(image, axis)?,
        };
    }
    Ok(image)
}

/// Rotates a [`BgraImage`] counter-clockwise by `0°`, `90°`, `180°`, or `270°`.
///
/// Uses 32x32 cache-blocked tiling so both source and destination blocks stay hot
/// in L1 CPU cache when transposing 12MP/48MP iPhone photos. Returns `image`
/// unchanged with zero allocation when `rotation == Rotation::Deg0`.
///
/// # Arguments
/// * `image` - Owned source [`BgraImage`].
/// * `rotation` - Counter-clockwise HEIF [`Rotation`] angle.
///
/// # Returns
/// Rotated [`BgraImage`] (width and height swapped for `90°` / `270°`).
///
/// # Errors
/// Returns [`DecodeError::InvalidBuffer`] on unexpected `usize` conversion overflow.
pub fn rotate_bgra(image: BgraImage, rotation: Rotation) -> Result<BgraImage> {
    if rotation == Rotation::Deg0 {
        return Ok(image);
    }

    let w = usize::try_from(image.width())
        .map_err(|_| DecodeError::InvalidBuffer("width exceeds usize"))?;
    let h = usize::try_from(image.height())
        .map_err(|_| DecodeError::InvalidBuffer("height exceeds usize"))?;
    let (new_w_u32, new_h_u32) = if rotation.swaps_axes() {
        (image.height(), image.width())
    } else {
        (image.width(), image.height())
    };
    let new_w = usize::try_from(new_w_u32)
        .map_err(|_| DecodeError::InvalidBuffer("rotated width exceeds usize"))?;

    let mut out = vec![0u8; image.pixels().len()];
    let (src_px, _) = image.pixels().as_chunks::<4>();
    let (dst_px, _) = out.as_chunks_mut::<4>();

    const TILE: usize = 32;
    let mut by = 0usize;
    while by < h {
        let y_end = by.saturating_add(TILE).min(h);
        let mut bx = 0usize;
        while bx < w {
            let x_end = bx.saturating_add(TILE).min(w);
            for y in by..y_end {
                let src_row_base = y.saturating_mul(w);
                for x in bx..x_end {
                    let src_idx = src_row_base.saturating_add(x);
                    let (dx, dy) = match rotation {
                        Rotation::Deg0 => (x, y),
                        Rotation::Deg90Ccw => (y, w.saturating_sub(1).saturating_sub(x)),
                        Rotation::Deg180 => (
                            w.saturating_sub(1).saturating_sub(x),
                            h.saturating_sub(1).saturating_sub(y),
                        ),
                        Rotation::Deg270Ccw => (h.saturating_sub(1).saturating_sub(y), x),
                    };
                    let dst_idx = dy.saturating_mul(new_w).saturating_add(dx);
                    if let (Some(&pixel), Some(slot)) =
                        (src_px.get(src_idx), dst_px.get_mut(dst_idx))
                    {
                        *slot = pixel;
                    }
                }
            }
            bx = x_end;
        }
        by = y_end;
    }

    BgraImage::try_new(new_w_u32, new_h_u32, out)
}

/// Mirrors a [`BgraImage`] according to ISO/IEC 23008-12:2022 `imir`.
///
/// # Arguments
/// * `image` - Owned source [`BgraImage`].
/// * `axis` - Flip direction: [`MirrorAxis::TopToBottom`] or [`MirrorAxis::LeftToRight`].
///
/// # Returns
/// Mirrored [`BgraImage`] with identical width and height.
///
/// # Errors
/// Returns [`DecodeError::InvalidBuffer`] on unexpected `usize` conversion overflow.
pub fn mirror_bgra(image: BgraImage, axis: MirrorAxis) -> Result<BgraImage> {
    let w = usize::try_from(image.width())
        .map_err(|_| DecodeError::InvalidBuffer("width exceeds usize"))?;
    let h = usize::try_from(image.height())
        .map_err(|_| DecodeError::InvalidBuffer("height exceeds usize"))?;

    let mut out = vec![0u8; image.pixels().len()];
    let (src_px, _) = image.pixels().as_chunks::<4>();
    let (dst_px, _) = out.as_chunks_mut::<4>();

    for y in 0..h {
        for x in 0..w {
            let src_idx = y.saturating_mul(w).saturating_add(x);
            let (dx, dy) = match axis {
                MirrorAxis::TopToBottom => (x, h.saturating_sub(1).saturating_sub(y)),
                MirrorAxis::LeftToRight => (w.saturating_sub(1).saturating_sub(x), y),
            };
            let dst_idx = dy.saturating_mul(w).saturating_add(dx);
            if let (Some(&pixel), Some(slot)) = (src_px.get(src_idx), dst_px.get_mut(dst_idx)) {
                *slot = pixel;
            }
        }
    }

    BgraImage::try_new(image.width(), image.height(), out)
}

/// Scales a [`BgraImage`] down to fit inside a `max_edge x max_edge` bounding box
/// while preserving aspect ratio (using bilinear interpolation).
///
/// Used by thumbnail providers (`shell-ext`) and the `.MOV` RGB32 fallback path to
/// satisfy Windows Explorer's requested `cx` thumbnail size without ever upscaling.
/// Images already fitting within `max_edge` on both axes are returned unchanged.
///
/// # Arguments
/// * `image` - Owned source [`BgraImage`].
/// * `max_edge` - Maximum allowed length in pixels for the longer side (must be `> 0`).
///
/// # Returns
/// Aspect-ratio-preserving [`BgraImage`] with `max(width, height) <= max_edge`.
///
/// # Errors
/// Returns [`DecodeError::InvalidBuffer`] if `max_edge == 0`.
pub fn scale_to_fit(image: BgraImage, max_edge: u32) -> Result<BgraImage> {
    if max_edge == 0 {
        return Err(DecodeError::InvalidBuffer(
            "target thumbnail max_edge must be non-zero",
        ));
    }

    let src_w = image.width();
    let src_h = image.height();
    if src_w <= max_edge && src_h <= max_edge {
        return Ok(image);
    }

    let (dst_w, dst_h) = if src_w >= src_h {
        let scaled_h = (u64::from(src_h) * u64::from(max_edge) + u64::from(src_w) / 2)
            / u64::from(src_w);
        (max_edge, u32::try_from(scaled_h).unwrap_or(1).max(1))
    } else {
        let scaled_w = (u64::from(src_w) * u64::from(max_edge) + u64::from(src_h) / 2)
            / u64::from(src_h);
        (u32::try_from(scaled_w).unwrap_or(1).max(1), max_edge)
    };

    let sw = usize::try_from(src_w).map_err(|_| DecodeError::InvalidBuffer("src_w overflow"))?;
    let sh = usize::try_from(src_h).map_err(|_| DecodeError::InvalidBuffer("src_h overflow"))?;
    let dw = usize::try_from(dst_w).map_err(|_| DecodeError::InvalidBuffer("dst_w overflow"))?;
    let dh = usize::try_from(dst_h).map_err(|_| DecodeError::InvalidBuffer("dst_h overflow"))?;

    let mut out = vec![0u8; dw.saturating_mul(dh).saturating_mul(4)];
    let (src_px, _) = image.pixels().as_chunks::<4>();
    let (dst_px, _) = out.as_chunks_mut::<4>();

    let x_scale = (src_w as f32) / (dst_w as f32);
    let y_scale = (src_h as f32) / (dst_h as f32);

    for dy in 0..dh {
        let sy_f = ((dy as f32 + 0.5) * y_scale - 0.5).clamp(0.0, (sh.saturating_sub(1)) as f32);
        let y0 = (sy_f.floor() as usize).min(sh.saturating_sub(1));
        let y1 = y0.saturating_add(1).min(sh.saturating_sub(1));
        let wy = sy_f - (y0 as f32);
        let inv_wy = 1.0 - wy;

        let row0_base = y0.saturating_mul(sw);
        let row1_base = y1.saturating_mul(sw);
        let dst_row_base = dy.saturating_mul(dw);

        for dx in 0..dw {
            let sx_f =
                ((dx as f32 + 0.5) * x_scale - 0.5).clamp(0.0, (sw.saturating_sub(1)) as f32);
            let x0 = (sx_f.floor() as usize).min(sw.saturating_sub(1));
            let x1 = x0.saturating_add(1).min(sw.saturating_sub(1));
            let wx = sx_f - (x0 as f32);
            let inv_wx = 1.0 - wx;

            let p00 = src_px
                .get(row0_base.saturating_add(x0))
                .copied()
                .unwrap_or([0, 0, 0, 255]);
            let p10 = src_px
                .get(row0_base.saturating_add(x1))
                .copied()
                .unwrap_or([0, 0, 0, 255]);
            let p01 = src_px
                .get(row1_base.saturating_add(x0))
                .copied()
                .unwrap_or([0, 0, 0, 255]);
            let p11 = src_px
                .get(row1_base.saturating_add(x1))
                .copied()
                .unwrap_or([0, 0, 0, 255]);

            let w00 = inv_wx * inv_wy;
            let w10 = wx * inv_wy;
            let w01 = inv_wx * wy;
            let w11 = wx * wy;

            let blend = |ch: usize| -> u8 {
                let c00 = f32::from(p00.get(ch).copied().unwrap_or(0));
                let c10 = f32::from(p10.get(ch).copied().unwrap_or(0));
                let c01 = f32::from(p01.get(ch).copied().unwrap_or(0));
                let c11 = f32::from(p11.get(ch).copied().unwrap_or(0));
                (c00 * w00 + c10 * w10 + c01 * w01 + c11 * w11)
                    .round()
                    .clamp(0.0, 255.0) as u8
            };

            if let Some(slot) = dst_px.get_mut(dst_row_base.saturating_add(dx)) {
                *slot = [blend(0), blend(1), blend(2), 255];
            }
        }
    }

    BgraImage::try_new(dst_w, dst_h, out)
}

/// Rotates a [`BgraImage`] **clockwise** by `0`, `90`, `180`, or `270` degrees.
///
/// Matches Windows Media Foundation's `MF_MT_VIDEO_ROTATION` convention for `.MOV`/MP4
/// videos by translating clockwise degrees into counter-clockwise [`rotate_bgra`] calls.
///
/// # Arguments
/// * `image` - Owned source [`BgraImage`].
/// * `cw_degrees` - Clockwise rotation angle in degrees (`0`, `90`, `180`, `270`; modulo 360).
///
/// # Returns
/// Upright rotated [`BgraImage`].
///
/// # Errors
/// Propagates any error from [`rotate_bgra`].
pub fn rotate_bgra_cw(image: BgraImage, cw_degrees: u32) -> Result<BgraImage> {
    match cw_degrees % 360 {
        0 => Ok(image),
        90 => rotate_bgra(image, Rotation::Deg270Ccw),
        180 => rotate_bgra(image, Rotation::Deg180),
        270 => rotate_bgra(image, Rotation::Deg90Ccw),
        _ => Ok(image),
    }
}

/// Computes a sparse 16x16 average luma (`0..=255`) from an NV12 Y plane
/// for O(1) near-black fade-in detection.
///
/// Samples at most 256 pixels regardless of whether the video is 720p or 4K,
/// letting [`crate::mov`] decide in microseconds whether frame 0 is solid black
/// and should be retried at 10% clip duration.
///
/// # Arguments
/// * `width` - Frame width in pixels.
/// * `height` - Frame height in pixels.
/// * `y_plane` - Borrowed NV12 luma plane bytes.
/// * `y_stride` - Byte stride between consecutive Y rows.
///
/// # Returns
/// Estimated average luma in `0..=255` (falls back to `128` if geometry is invalid).
#[must_use]
pub fn estimate_nv12_mean_luma(width: u32, height: u32, y_plane: &[u8], y_stride: usize) -> u8 {
    let Ok(w) = usize::try_from(width) else {
        return 128;
    };
    let Ok(h) = usize::try_from(height) else {
        return 128;
    };
    if w == 0 || h == 0 || y_stride < w {
        return 128;
    }

    let mut sum: u64 = 0;
    let mut count: u64 = 0;
    let grid: usize = 16;
    for gy in 0..grid {
        let sy = (gy.saturating_mul(h).saturating_add(h / 2)) / grid;
        let row_base = sy.min(h.saturating_sub(1)).saturating_mul(y_stride);
        for gx in 0..grid {
            let sx = (gx.saturating_mul(w).saturating_add(w / 2)) / grid;
            let idx = row_base.saturating_add(sx.min(w.saturating_sub(1)));
            if let Some(&y) = y_plane.get(idx) {
                sum = sum.saturating_add(u64::from(y));
                count = count.saturating_add(1);
            }
        }
    }
    sum.checked_div(count).unwrap_or(128).min(255) as u8
}

/// Converts and directly downscales an NV12 frame into a 32-bit [`BgraImage`]
/// fitting inside `max_edge x max_edge` (never upscaling), with optional HDR tone-mapping.
///
/// For 1080p/4K video thumbnails (`max_edge <= 256`), sampling the NV12 planes
/// directly (with a 2x2 luma box filter when downscaling by >= 2x) avoids
/// converting millions of unused pixels to full-res BGRA, completing in under 0.5 ms.
///
/// # Arguments
/// * `width` - Source NV12 frame width in pixels.
/// * `height` - Source NV12 frame height in pixels.
/// * `y_plane` - Borrowed luma plane slice.
/// * `y_stride` - Luma row stride in bytes (`>= width`).
/// * `uv_plane` - Borrowed interleaved UV chroma plane slice.
/// * `uv_stride` - Chroma row stride in bytes.
/// * `matrix` - YCbCr color matrix ([`ColorMatrix`]).
/// * `hdr_transfer` - HDR-to-SDR tone-mapping curve ([`HdrTransfer`]).
/// * `max_edge` - Maximum output edge in pixels (`0` disables downscaling).
///
/// # Returns
/// Downscaled (and optionally HDR-tone-mapped) 32-bit [`BgraImage`].
///
/// # Errors
/// * [`DecodeError::InvalidBuffer`] if dimensions are zero or planes/strides are too small.
/// * [`DecodeError::DimensionsExceeded`] if dimensions exceed [`MAX_IMAGE_EDGE`].
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_bgra_scaled(
    width: u32,
    height: u32,
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    matrix: ColorMatrix,
    hdr_transfer: HdrTransfer,
    max_edge: u32,
) -> Result<BgraImage> {
    if width == 0 || height == 0 {
        return Err(DecodeError::InvalidBuffer(
            "NV12 frame width and height must be non-zero",
        ));
    }
    if width > MAX_IMAGE_EDGE || height > MAX_IMAGE_EDGE {
        return Err(DecodeError::DimensionsExceeded {
            width,
            height,
            max_edge: MAX_IMAGE_EDGE,
        });
    }

    let (dst_w, dst_h) = if max_edge == 0 || (width <= max_edge && height <= max_edge) {
        (width, height)
    } else if width >= height {
        let scaled_h = ((u64::from(height) * u64::from(max_edge) + u64::from(width) / 2)
            / u64::from(width))
        .max(1) as u32;
        (max_edge, scaled_h)
    } else {
        let scaled_w = ((u64::from(width) * u64::from(max_edge) + u64::from(height) / 2)
            / u64::from(height))
        .max(1) as u32;
        (scaled_w, max_edge)
    };

    if dst_w == width && dst_h == height && hdr_transfer == HdrTransfer::Sdr {
        return nv12_to_bgra(width, height, y_plane, y_stride, uv_plane, uv_stride, matrix);
    }

    let src_w =
        usize::try_from(width).map_err(|_| DecodeError::InvalidBuffer("width exceeds usize"))?;
    let src_h =
        usize::try_from(height).map_err(|_| DecodeError::InvalidBuffer("height exceeds usize"))?;
    let out_w =
        usize::try_from(dst_w).map_err(|_| DecodeError::InvalidBuffer("dst_w exceeds usize"))?;
    let out_h =
        usize::try_from(dst_h).map_err(|_| DecodeError::InvalidBuffer("dst_h exceeds usize"))?;

    let uv_rows = src_h.div_ceil(2);
    let min_uv_stride = src_w.div_ceil(2).saturating_mul(2);
    if y_stride < src_w || uv_stride < min_uv_stride {
        return Err(DecodeError::InvalidBuffer(
            "NV12 stride is smaller than frame dimensions",
        ));
    }
    let min_y_len = src_h
        .saturating_sub(1)
        .checked_mul(y_stride)
        .and_then(|n| n.checked_add(src_w))
        .ok_or(DecodeError::InvalidBuffer("NV12 Y plane length overflow"))?;
    let min_uv_len = uv_rows
        .saturating_sub(1)
        .checked_mul(uv_stride)
        .and_then(|n| n.checked_add(min_uv_stride))
        .ok_or(DecodeError::InvalidBuffer("NV12 UV plane length overflow"))?;
    if y_plane.len() < min_y_len || uv_plane.len() < min_uv_len {
        return Err(DecodeError::InvalidBuffer(
            "NV12 plane shorter than declared dimensions",
        ));
    }

    let out_bytes = out_w
        .checked_mul(out_h)
        .and_then(|n| n.checked_mul(4))
        .ok_or(DecodeError::DimensionsExceeded {
            width: dst_w,
            height: dst_h,
            max_edge: MAX_IMAGE_EDGE,
        })?;
    let mut pixels = vec![0u8; out_bytes];
    let c = matrix.coeffs();
    let lut = build_hdr_lut(hdr_transfer);
    let box_filter = src_w >= out_w.saturating_mul(2) && src_h >= out_h.saturating_mul(2);

    let (dst_px, _) = pixels.as_chunks_mut::<4>();
    for dy in 0..out_h {
        let sy = (dy.saturating_mul(src_h).saturating_add(src_h / 2) / out_h)
            .min(src_h.saturating_sub(1));
        let sy2 = sy.saturating_add(1).min(src_h.saturating_sub(1));
        let y_row0 = sy.saturating_mul(y_stride);
        let y_row1 = sy2.saturating_mul(y_stride);
        let uv_row = (sy / 2).saturating_mul(uv_stride);
        let dst_row_base = dy.saturating_mul(out_w);

        for dx in 0..out_w {
            let sx = (dx.saturating_mul(src_w).saturating_add(src_w / 2) / out_w)
                .min(src_w.saturating_sub(1));

            let y_val = if box_filter {
                let sx2 = sx.saturating_add(1).min(src_w.saturating_sub(1));
                let y00 = i32::from(y_plane.get(y_row0.saturating_add(sx)).copied().unwrap_or(0));
                let y10 = i32::from(
                    y_plane
                        .get(y_row0.saturating_add(sx2))
                        .copied()
                        .unwrap_or(0),
                );
                let y01 = i32::from(y_plane.get(y_row1.saturating_add(sx)).copied().unwrap_or(0));
                let y11 = i32::from(
                    y_plane
                        .get(y_row1.saturating_add(sx2))
                        .copied()
                        .unwrap_or(0),
                );
                (y00 + y10 + y01 + y11 + 2) >> 2
            } else {
                i32::from(y_plane.get(y_row0.saturating_add(sx)).copied().unwrap_or(0))
            };

            let uv_idx = uv_row.saturating_add((sx & !1).min(min_uv_stride.saturating_sub(2)));
            let u = i32::from(uv_plane.get(uv_idx).copied().unwrap_or(128)) - 128;
            let v = i32::from(
                uv_plane
                    .get(uv_idx.saturating_add(1))
                    .copied()
                    .unwrap_or(128),
            ) - 128;

            let y_term = (y_val - c.y_offset) * c.cy + 128;
            let mut r = ((y_term + c.cr_v * v) >> 8).clamp(0, 255) as u8;
            let mut g = ((y_term + c.cg_u * u + c.cg_v * v) >> 8).clamp(0, 255) as u8;
            let mut b = ((y_term + c.cb_u * u) >> 8).clamp(0, 255) as u8;

            if let Some(table) = lut.as_ref() {
                r = table.get(usize::from(r)).copied().unwrap_or(r);
                g = table.get(usize::from(g)).copied().unwrap_or(g);
                b = table.get(usize::from(b)).copied().unwrap_or(b);
            }

            if let Some(slot) = dst_px.get_mut(dst_row_base.saturating_add(dx)) {
                *slot = [b, g, r, 255];
            }
        }
    }

    BgraImage::try_new(dst_w, dst_h, pixels)
}

/// Precomputes a 256-entry per-channel HDR -> sRGB tone-mapping lookup table (LUT).
///
/// Using a 256-byte LUT lets [`nv12_to_bgra_scaled`] tone-map pixels with 3 array
/// lookups instead of expensive `powf`/`exp` floating-point math per pixel.
///
/// # Arguments
/// * `transfer` - HDR transfer function ([`HdrTransfer::Hlg`], [`HdrTransfer::Pq`], or `Sdr`).
///
/// # Returns
/// `None` for [`HdrTransfer::Sdr`], or `Some([u8; 256])` mapping 8-bit HDR RGB -> 8-bit sRGB.
fn build_hdr_lut(transfer: HdrTransfer) -> Option<[u8; 256]> {
    match transfer {
        HdrTransfer::Sdr => None,
        HdrTransfer::Hlg => {
            // ARIB STD-B67 inverse OETF -> soft Reinhard rolloff -> sRGB OETF.
            let mut lut = [0u8; 256];
            for (i, slot) in lut.iter_mut().enumerate() {
                let e = (i as f32) / 255.0;
                let linear = if e <= 0.5 {
                    (e * e) / 3.0
                } else {
                    (((e - 0.559_910_7) / 0.178_832_8).exp() + 0.284_668_9) / 12.0
                };
                // Exposure-matched soft shoulder (keeps midtones natural, avoids highlight clipping).
                let exposed = linear * 2.2;
                let mapped = exposed / (1.0 + exposed * 0.75);
                *slot = linear_to_srgb_u8(mapped);
            }
            Some(lut)
        }
        HdrTransfer::Pq => {
            // SMPTE ST 2084 EOTF -> Reinhard tone-map -> sRGB OETF.
            const M1: f32 = 0.159_301_76;
            const M2: f32 = 78.843_75;
            const C1: f32 = 0.835_937_5;
            const C2: f32 = 18.851_562;
            const C3: f32 = 18.687_5;

            let mut lut = [0u8; 256];
            for (i, slot) in lut.iter_mut().enumerate() {
                let e = (i as f32) / 255.0;
                let ep = e.powf(1.0 / M2);
                let num = (ep - C1).max(0.0);
                let den = (C2 - C3 * ep).max(1e-6);
                let nits_norm = (num / den).powf(1.0 / M1);
                // Map 10,000-nit PQ domain to SDR with 203-nit reference white (~50x scale).
                let exposed = nits_norm * 40.0;
                let mapped = exposed / (1.0 + exposed);
                *slot = linear_to_srgb_u8(mapped);
            }
            Some(lut)
        }
    }
}

/// Encodes a linear-light channel value in `[0.0, 1.0]` into an 8-bit sRGB byte (`0..=255`).
#[inline]
fn linear_to_srgb_u8(v: f32) -> u8 {
    let clamped = v.clamp(0.0, 1.0);
    let srgb = if clamped <= 0.003_130_8 {
        clamped * 12.92
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0).round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_converts_black_and_white_full_range() {
        let y = [255u8; 4];
        let uv = [128u8, 128u8];
        let img = nv12_to_bgra(2, 2, &y, 2, &uv, 2, ColorMatrix::Bt601Full).unwrap();
        assert_eq!(img.pixels(), &[255u8; 16]);

        let y0 = [0u8; 4];
        let img0 = nv12_to_bgra(2, 2, &y0, 2, &uv, 2, ColorMatrix::Bt601Full).unwrap();
        assert_eq!(
            img0.pixels(),
            &[0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255]
        );
    }

    #[test]
    fn nv12_respects_padded_strides() {
        let y = [255, 255, 0, 0, 0, 0, 99, 99];
        let uv = [128, 128, 77, 77];
        let img = nv12_to_bgra(2, 2, &y, 4, &uv, 4, ColorMatrix::Bt601Full).unwrap();
        assert_eq!(&img.pixels()[0..8], &[255, 255, 255, 255, 255, 255, 255, 255]);
        assert_eq!(&img.pixels()[8..16], &[0, 0, 0, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn rotates_270_ccw_and_90_ccw_accurately() {
        let src = BgraImage::try_new(2, 1, vec![1, 0, 0, 255, 2, 0, 0, 255]).unwrap();

        let r270 = rotate_bgra(src.clone(), Rotation::Deg270Ccw).unwrap();
        assert_eq!((r270.width(), r270.height()), (1, 2));
        assert_eq!(r270.pixels(), &[1, 0, 0, 255, 2, 0, 0, 255]);

        let r90 = rotate_bgra(src, Rotation::Deg90Ccw).unwrap();
        assert_eq!((r90.width(), r90.height()), (1, 2));
        assert_eq!(r90.pixels(), &[2, 0, 0, 255, 1, 0, 0, 255]);
    }

    #[test]
    fn crops_top_left_subregion() {
        let mut px = Vec::new();
        for i in 1u8..=6 {
            px.extend_from_slice(&[i, 0, 0, 255]);
        }
        let src = BgraImage::try_new(3, 2, px).unwrap();
        let cropped = crop_bgra(src, 2, 2).unwrap();
        assert_eq!((cropped.width(), cropped.height()), (2, 2));
        assert_eq!(
            cropped.pixels(),
            &[1, 0, 0, 255, 2, 0, 0, 255, 4, 0, 0, 255, 5, 0, 0, 255]
        );
    }

    #[test]
    fn scale_to_fit_preserves_aspect_ratio_and_skips_upscaling() {
        // Portrait 240x320 scaled to max_edge=256 -> 192x256
        let portrait = BgraImage::try_new(240, 320, vec![200u8; 240 * 320 * 4]).unwrap();
        let scaled = scale_to_fit(portrait, 256).unwrap();
        assert_eq!((scaled.width(), scaled.height()), (192, 256));

        // Landscape 320x240 scaled to max_edge=96 -> 96x72
        let landscape = BgraImage::try_new(320, 240, vec![128u8; 320 * 240 * 4]).unwrap();
        let scaled_l = scale_to_fit(landscape, 96).unwrap();
        assert_eq!((scaled_l.width(), scaled_l.height()), (96, 72));

        // Already smaller 100x80 inside 256 -> unchanged
        let small = BgraImage::try_new(100, 80, vec![64u8; 100 * 80 * 4]).unwrap();
        let same = scale_to_fit(small, 256).unwrap();
        assert_eq!((same.width(), same.height()), (100, 80));
    }
}
