//! Full-resolution `.HEIC` grid stitcher, `ispe` cropper, and `irot`/`imir` pipeline.
//!
//! # Parallel Decoding Architecture
//! Standard 12MP/48MP iPhone `.HEIC` photos are stored as a `grid` of 48+
//! independent 512x512 HEVC tiles. To decode them quickly for WIC (Windows Photos)
//! or thumbnail fallback:
//! 1. All tile Annex-B bitstreams are read sequentially from `reader` upfront
//!    (~0.6–1.7 MB total, <2 ms) so worker threads never contend on stream I/O.
//! 2. Tile 0 is decoded first to learn the exact coded tile dimensions `(cell_w, cell_h)`.
//! 3. Remaining tiles are decoded in parallel via `std::thread::scope` (Rust's
//!    structured concurrency: threads are guaranteed to join before the scope exits,
//!    so they can borrow local buffers without `Arc` overhead), with each worker
//!    thread creating and reusing its own [`HevcMft`].
//! 4. Each decoded tile is blitted directly onto the `ispe`-sized output canvas via
//!    `blit_tile_clipped`, clipping overhanging right/bottom edges on the fly.
//! 5. Finally, ordered `irot`/`imir` orientation transforms are applied.

use std::io::{Read, Seek};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use heif_parser::{MAX_HEVC_ITEM_BYTES, ParsedHeic};

use crate::color::{ColorMatrix, apply_transforms, crop_bgra};
use crate::mft::{DEFAULT_PROBE_HEIGHT, DEFAULT_PROBE_WIDTH, HevcMft, MfSession};
use crate::{BgraImage, DecodeError, MAX_IMAGE_EDGE, Result};

/// Maximum parallel HEVC tile worker threads per image decode.
const MAX_TILE_WORKERS: usize = 8;

/// Decodes a full-resolution `.HEIC` image (either a tiled `grid` or a single `hvc1` item)
/// into an upright, cropped 32-bit [`BgraImage`].
///
/// Convenience entry point that parses container metadata and calls
/// [`decode_heic_full_from_parsed`].
///
/// # Arguments
/// * `reader` - Seekable stream containing a `.HEIC` file.
///
/// # Returns
/// Upright, `ispe`-cropped full-resolution 32-bit [`BgraImage`].
///
/// # Errors
/// Propagates [`DecodeError::Heif`], [`DecodeError::DimensionsExceeded`],
/// [`DecodeError::NoHevcMftFound`], [`DecodeError::MediaFoundation`], or [`DecodeError::InvalidBuffer`].
pub fn decode_heic_full<R: Read + Seek>(reader: &mut R) -> Result<BgraImage> {
    let parsed = heif_parser::parse_heic(reader)?;
    decode_heic_full_from_parsed(reader, &parsed)
}

/// Decodes a full-resolution `.HEIC` image using already-parsed container metadata.
///
/// Called directly by `shell-ext`'s WIC decoder (`HeicWicFrame`) and as a fallback
/// by the thumbnail provider when a `.HEIC` has no embedded `thmb`, ensuring container
/// metadata is parsed only once per file.
///
/// # Arguments
/// * `reader` - Seekable stream backing `parsed`.
/// * `parsed` - Container metadata produced by `heif_parser::parse_heic`.
///
/// # Returns
/// Upright, `ispe`-cropped full-resolution 32-bit [`BgraImage`].
///
/// # Errors
/// Propagates [`DecodeError`] from tile/frame extraction, Media Foundation decoding,
/// canvas allocation, or orientation transforms.
pub fn decode_heic_full_from_parsed<R: Read + Seek>(
    reader: &mut R,
    parsed: &ParsedHeic,
) -> Result<BgraImage> {
    let session = MfSession::startup()?;
    let primary_props = parsed.primary_properties();

    let canvas = match &parsed.items.primary_grid {
        Some(grid) => decode_tiled_grid(reader, parsed, grid, &session)?,
        None => decode_single_primary(reader, parsed, &session)?,
    };

    match primary_props {
        Some(props) if !props.transforms.is_empty() => apply_transforms(canvas, &props.transforms),
        _ => Ok(canvas),
    }
}

/// Decodes a non-grid single-item `hvc1` primary image and crops it to `ispe` if padded.
fn decode_single_primary<R: Read + Seek>(
    reader: &mut R,
    parsed: &ParsedHeic,
    session: &MfSession,
) -> Result<BgraImage> {
    let primary_id = parsed.items.primary_item_id;
    let ispe = parsed.coded_dimensions();
    if let Some(dims) = ispe
        && (dims.width > MAX_IMAGE_EDGE || dims.height > MAX_IMAGE_EDGE)
    {
        return Err(DecodeError::DimensionsExceeded {
            width: dims.width,
            height: dims.height,
            max_edge: MAX_IMAGE_EDGE,
        });
    }

    let (init_w, init_h) = ispe.map_or((DEFAULT_PROBE_WIDTH, DEFAULT_PROBE_HEIGHT), |d| {
        (d.width, d.height)
    });

    let annex_b = parsed.extract_item_annex_b(reader, primary_id, MAX_HEVC_ITEM_BYTES)?;
    let mut mft = HevcMft::create(session, init_w, init_h)?;
    let image = mft.decode_annex_b(&annex_b, ColorMatrix::Bt601Full)?;

    if let Some(dims) = ispe
        && (image.width() > dims.width || image.height() > dims.height)
    {
        crop_bgra(image, dims.width, dims.height)
    } else {
        Ok(image)
    }
}

/// Decodes all tiles of a `grid` primary item (in parallel across up to `MAX_TILE_WORKERS`
/// threads) and blits them into a single `ispe`-sized pre-rotation BGRA canvas.
///
/// # Arguments
/// * `reader` - Seekable stream used to read all tile Annex-B payloads upfront.
/// * `parsed` - Parsed container metadata (for `ispe` target dimensions and `hvcC`).
/// * `grid` - Validated `ImageGrid` descriptor giving rows, columns, and ordered tile IDs.
/// * `session` - Active [`MfSession`] on the calling thread for decoding tile 0.
///
/// # Returns
/// Pre-rotation stitched [`BgraImage`] cropped to `ispe` (or `grid.output_width x grid.output_height`).
fn decode_tiled_grid<R: Read + Seek>(
    reader: &mut R,
    parsed: &ParsedHeic,
    grid: &heif_parser::ImageGrid,
    session: &MfSession,
) -> Result<BgraImage> {
    // Target cropped dimensions prior to `irot`/`imir` (prefer `ispe`, fall back to `grid` output).
    let (target_w, target_h) = parsed
        .coded_dimensions()
        .map_or((grid.output_width, grid.output_height), |d| {
            (d.width, d.height)
        });

    if target_w == 0 || target_h == 0 {
        return Err(DecodeError::InvalidBuffer(
            "HEIC grid target dimensions must be non-zero",
        ));
    }
    if target_w > MAX_IMAGE_EDGE || target_h > MAX_IMAGE_EDGE {
        return Err(DecodeError::DimensionsExceeded {
            width: target_w,
            height: target_h,
            max_edge: MAX_IMAGE_EDGE,
        });
    }

    let canvas_w = usize::try_from(target_w)
        .map_err(|_| DecodeError::InvalidBuffer("target width exceeds usize"))?;
    let canvas_h = usize::try_from(target_h)
        .map_err(|_| DecodeError::InvalidBuffer("target height exceeds usize"))?;
    let canvas_bytes = canvas_w
        .checked_mul(canvas_h)
        .and_then(|px| px.checked_mul(4))
        .ok_or(DecodeError::DimensionsExceeded {
            width: target_w,
            height: target_h,
            max_edge: MAX_IMAGE_EDGE,
        })?;

    let cols = usize::try_from(grid.columns)
        .map_err(|_| DecodeError::InvalidBuffer("grid column count exceeds usize"))?;
    if cols == 0 || grid.tile_item_ids.is_empty() {
        return Err(DecodeError::InvalidBuffer(
            "grid must have non-zero columns and tiles",
        ));
    }

    // Read all tile Annex-B bitstreams sequentially from the reader (~0.6-1.7 MB total, <2ms)
    // so worker threads can decode tiles in parallel with zero stream lock contention.
    let mut tile_streams = Vec::with_capacity(grid.tile_item_ids.len());
    for &tile_id in &grid.tile_item_ids {
        tile_streams.push(parsed.extract_item_annex_b(reader, tile_id, MAX_HEVC_ITEM_BYTES)?);
    }

    let (init_tile_w, init_tile_h) = parsed
        .primary_tile_dimensions()
        .map_or((DEFAULT_PROBE_WIDTH, DEFAULT_PROBE_HEIGHT), |d| {
            (d.width, d.height)
        });

    let mut canvas = vec![0u8; canvas_bytes];

    // Decode tile 0 first to determine exact decoded cell pitch `(cell_w, cell_h)`.
    let first_stream = tile_streams
        .first()
        .ok_or(DecodeError::InvalidBuffer("grid contains zero tiles"))?;
    let mut main_mft = HevcMft::create(session, init_tile_w, init_tile_h)?;
    let first_tile = main_mft.decode_annex_b(first_stream, ColorMatrix::Bt601Full)?;
    let (cell_w, cell_h) = (first_tile.width(), first_tile.height());
    blit_tile_clipped(&mut canvas, target_w, target_h, &first_tile, 0, 0)?;

    let remaining = tile_streams.len().saturating_sub(1);
    if remaining == 0 {
        return BgraImage::try_new(target_w, target_h, canvas);
    }

    let hw_threads = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    let worker_count = hw_threads.min(remaining).min(MAX_TILE_WORKERS);

    if worker_count <= 1 {
        // Sequential path for single-core or 2-tile grids (reuses `main_mft`).
        for (idx, annex_b) in tile_streams.iter().enumerate().skip(1) {
            let tile = main_mft.decode_annex_b(annex_b, ColorMatrix::Bt601Full)?;
            let (dst_x, dst_y) = tile_origin(idx, cols, cell_w, cell_h, target_w, target_h)?;
            blit_tile_clipped(&mut canvas, target_w, target_h, &tile, dst_x, dst_y)?;
        }
        return BgraImage::try_new(target_w, target_h, canvas);
    }

    // Drop `main_mft` before fanning out workers so worker 0 doesn't duplicate resources needlessly.
    drop(main_mft);

    let next_idx = AtomicUsize::new(1);
    let failed = AtomicBool::new(false);
    let first_error: Mutex<Option<DecodeError>> = Mutex::new(None);
    let canvas_mutex: Mutex<&mut [u8]> = Mutex::new(&mut canvas);

    let streams_ref: &[Vec<u8>] = &tile_streams;

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                let Ok(worker_session) = MfSession::startup() else {
                    record_error(&failed, &first_error, DecodeError::Unsupported("worker MFStartup failed"));
                    return;
                };
                let mut mft = match HevcMft::create(&worker_session, cell_w, cell_h) {
                    Ok(m) => m,
                    Err(err) => {
                        record_error(&failed, &first_error, err);
                        return;
                    }
                };

                loop {
                    if failed.load(Ordering::Acquire) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    let Some(annex_b) = streams_ref.get(idx) else {
                        break;
                    };

                    let tile = match mft.decode_annex_b(annex_b, ColorMatrix::Bt601Full) {
                        Ok(t) => t,
                        Err(err) => {
                            record_error(&failed, &first_error, err);
                            break;
                        }
                    };

                    let (dst_x, dst_y) =
                        match tile_origin(idx, cols, cell_w, cell_h, target_w, target_h) {
                            Ok(coords) => coords,
                            Err(err) => {
                                record_error(&failed, &first_error, err);
                                break;
                            }
                        };

                    let Ok(mut canvas_guard) = canvas_mutex.lock() else {
                        record_error(
                            &failed,
                            &first_error,
                            DecodeError::InvalidBuffer("canvas mutex poisoned"),
                        );
                        break;
                    };
                    if let Err(err) =
                        blit_tile_clipped(&mut canvas_guard, target_w, target_h, &tile, dst_x, dst_y)
                    {
                        record_error(&failed, &first_error, err);
                        break;
                    }
                }
            });
        }
    });

    if let Ok(mut err_guard) = first_error.lock()
        && let Some(err) = err_guard.take()
    {
        return Err(err);
    }

    BgraImage::try_new(target_w, target_h, canvas)
}

/// Atomically signals worker cancellation and records the first [`DecodeError`] encountered.
fn record_error(failed: &AtomicBool, slot: &Mutex<Option<DecodeError>>, err: DecodeError) {
    failed.store(true, Ordering::Release);
    if let Ok(mut guard) = slot.lock()
        && guard.is_none()
    {
        *guard = Some(err);
    }
}

/// Computes the top-left pixel coordinates `(dst_x, dst_y)` on the canvas for row-major tile `idx`.
///
/// # Arguments
/// * `idx` - Zero-based tile index in `ImageGrid::tile_item_ids`.
/// * `cols` - Number of columns in the grid.
/// * `cell_w` - Decoded tile width in pixels (from tile 0).
/// * `cell_h` - Decoded tile height in pixels (from tile 0).
/// * `target_w` - Canvas width in pixels (used for error context on overflow).
/// * `target_h` - Canvas height in pixels (used for error context on overflow).
///
/// # Returns
/// Pixel origin `((idx % cols) * cell_w, (idx / cols) * cell_h)`.
///
/// # Errors
/// Returns [`DecodeError::DimensionsExceeded`] or [`DecodeError::InvalidBuffer`] on integer overflow.
fn tile_origin(
    idx: usize,
    cols: usize,
    cell_w: u32,
    cell_h: u32,
    target_w: u32,
    target_h: u32,
) -> Result<(u32, u32)> {
    let row =
        u32::try_from(idx / cols).map_err(|_| DecodeError::InvalidBuffer("grid row exceeds u32"))?;
    let col =
        u32::try_from(idx % cols).map_err(|_| DecodeError::InvalidBuffer("grid col exceeds u32"))?;

    let dst_x = col.checked_mul(cell_w).ok_or(DecodeError::DimensionsExceeded {
        width: target_w,
        height: target_h,
        max_edge: MAX_IMAGE_EDGE,
    })?;
    let dst_y = row.checked_mul(cell_h).ok_or(DecodeError::DimensionsExceeded {
        width: target_w,
        height: target_h,
        max_edge: MAX_IMAGE_EDGE,
    })?;
    Ok((dst_x, dst_y))
}

/// Blits `tile` into `canvas` (`canvas_w x canvas_h`, tightly packed 32-bit BGRA)
/// at pixel origin `(dst_x, dst_y)`, clipping any right/bottom overhang beyond
/// `canvas_w x canvas_h` directly during the copy.
///
/// Because iPhone photo grids (e.g., 8x6 tiles of 512x512 = 4096x3072) exceed the
/// `ispe` sensor crop (4032x3024), clipping during blitting avoids allocating and
/// later cropping a larger intermediate buffer.
///
/// # Arguments
/// * `canvas` - Mutable BGRA destination buffer (`canvas_w * canvas_h * 4` bytes).
/// * `canvas_w` - Target canvas width in pixels.
/// * `canvas_h` - Target canvas height in pixels.
/// * `tile` - Decoded [`BgraImage`] for one grid cell.
/// * `dst_x` - Destination left pixel X coordinate on `canvas`.
/// * `dst_y` - Destination top pixel Y coordinate on `canvas`.
///
/// # Errors
/// Returns [`DecodeError::InvalidBuffer`] if byte-offset arithmetic overflows or
/// `canvas` is smaller than `canvas_w * canvas_h * 4`.
pub(crate) fn blit_tile_clipped(
    canvas: &mut [u8],
    canvas_w: u32,
    canvas_h: u32,
    tile: &BgraImage,
    dst_x: u32,
    dst_y: u32,
) -> Result<()> {
    if dst_x >= canvas_w || dst_y >= canvas_h {
        return Ok(());
    }

    let copy_w = tile.width().min(canvas_w.saturating_sub(dst_x));
    let copy_h = tile.height().min(canvas_h.saturating_sub(dst_y));
    if copy_w == 0 || copy_h == 0 {
        return Ok(());
    }

    let canvas_stride = usize::try_from(canvas_w)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or(DecodeError::InvalidBuffer("canvas stride overflow"))?;
    let tile_stride = usize::try_from(tile.stride())
        .map_err(|_| DecodeError::InvalidBuffer("tile stride exceeds usize"))?;
    let copy_bytes = usize::try_from(copy_w)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or(DecodeError::InvalidBuffer("tile copy row bytes overflow"))?;
    let dst_x_bytes = usize::try_from(dst_x)
        .ok()
        .and_then(|x| x.checked_mul(4))
        .ok_or(DecodeError::InvalidBuffer("dst_x byte offset overflow"))?;
    let dst_y_usize = usize::try_from(dst_y)
        .map_err(|_| DecodeError::InvalidBuffer("dst_y exceeds usize"))?;
    let copy_h_usize = usize::try_from(copy_h)
        .map_err(|_| DecodeError::InvalidBuffer("copy_h exceeds usize"))?;

    let tile_pixels = tile.pixels();

    for y in 0..copy_h_usize {
        let src_start = y
            .checked_mul(tile_stride)
            .ok_or(DecodeError::InvalidBuffer("tile src row offset overflow"))?;
        let src_end = src_start
            .checked_add(copy_bytes)
            .ok_or(DecodeError::InvalidBuffer("tile src row end overflow"))?;

        let dst_row_idx = dst_y_usize
            .checked_add(y)
            .ok_or(DecodeError::InvalidBuffer("canvas dst row overflow"))?;
        let dst_start = dst_row_idx
            .checked_mul(canvas_stride)
            .and_then(|n| n.checked_add(dst_x_bytes))
            .ok_or(DecodeError::InvalidBuffer("canvas dst byte offset overflow"))?;
        let dst_end = dst_start
            .checked_add(copy_bytes)
            .ok_or(DecodeError::InvalidBuffer("canvas dst end overflow"))?;

        let src_row = tile_pixels
            .get(src_start..src_end)
            .ok_or(DecodeError::InvalidBuffer("tile source slice out of bounds"))?;
        let dst_row = canvas
            .get_mut(dst_start..dst_end)
            .ok_or(DecodeError::InvalidBuffer(
                "canvas destination slice out of bounds",
            ))?;
        dst_row.copy_from_slice(src_row);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_tile(w: u32, h: u32, bgra: [u8; 4]) -> BgraImage {
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            pixels.extend_from_slice(&bgra);
        }
        BgraImage::try_new(w, h, pixels).unwrap()
    }

    #[test]
    fn blits_2x2_tiles_with_right_and_bottom_overhang_clipping() {
        let mut canvas = vec![0u8; 6 * 5 * 4];
        let tl = solid_tile(4, 4, [10, 0, 0, 255]);
        let tr = solid_tile(4, 4, [20, 0, 0, 255]);
        let bl = solid_tile(4, 4, [30, 0, 0, 255]);
        let br = solid_tile(4, 4, [40, 0, 0, 255]);

        blit_tile_clipped(&mut canvas, 6, 5, &tl, 0, 0).unwrap();
        blit_tile_clipped(&mut canvas, 6, 5, &tr, 4, 0).unwrap();
        blit_tile_clipped(&mut canvas, 6, 5, &bl, 0, 4).unwrap();
        blit_tile_clipped(&mut canvas, 6, 5, &br, 4, 4).unwrap();

        let img = BgraImage::try_new(6, 5, canvas).unwrap();
        let pixel_at = |x: usize, y: usize| -> [u8; 4] {
            let idx = (y * 6 + x) * 4;
            [
                img.pixels()[idx],
                img.pixels()[idx + 1],
                img.pixels()[idx + 2],
                img.pixels()[idx + 3],
            ]
        };

        assert_eq!(pixel_at(0, 0), [10, 0, 0, 255]);
        assert_eq!(pixel_at(3, 3), [10, 0, 0, 255]);
        assert_eq!(pixel_at(4, 0), [20, 0, 0, 255]);
        assert_eq!(pixel_at(5, 3), [20, 0, 0, 255]);
        assert_eq!(pixel_at(0, 4), [30, 0, 0, 255]);
        assert_eq!(pixel_at(3, 4), [30, 0, 0, 255]);
        assert_eq!(pixel_at(4, 4), [40, 0, 0, 255]);
        assert_eq!(pixel_at(5, 4), [40, 0, 0, 255]);
    }
}
