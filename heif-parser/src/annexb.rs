//! Pure-Rust `hvcC` + length-prefixed NALU to Annex-B (`.h265`) converter.
//!
//! # Why This Module Exists
//! ISO-BMFF / `.HEIC` stores HEVC decoder parameter sets (VPS, SPS, PPS)
//! out-of-band inside the `hvcC` property box, and frames each slice NAL unit
//! (NALU) in `mdat` with a big-endian byte length prefix (typically 4 bytes).
//! Windows Media Foundation's HEVC `IMFTransform`, however, expects an Annex-B
//! elementary stream where every parameter set and slice NALU is preceded by a
//! 4-byte start code (`0x00 0x00 0x00 0x01`).
//!
//! This module bridges that format gap in pure, panic-free Rust.

use std::io::{Read, Seek};

use crate::error::{HeifError, Result};
use crate::props::{HevcConfig, ParsedHeic};

/// Standard 4-byte Annex-B start code (`00 00 00 01`).
pub const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// Maximum single HEVC item payload read into memory (32 MiB) as a DoS guard.
pub const MAX_HEVC_ITEM_BYTES: usize = 32 * 1024 * 1024;

/// Converts an item's [`HevcConfig`] (`hvcC`) and raw length-prefixed `mdat`
/// bytes into a valid Annex-B `.h265` bitstream.
///
/// Emits `[start_code + VPS..., start_code + SPS..., start_code + PPS...]`
/// followed by `[start_code + slice_nalu...]` for every NALU in `raw_mdat`.
/// Performs a bounds-checked validation pass first so corrupted or truncated
/// NALU lengths fail cleanly before allocating the output buffer, then
/// pre-allocates the exact required `Vec<u8>` capacity in one allocation.
///
/// # Arguments
/// * `hvcc` - Parsed `hvcC` configuration providing `nalu_length_size` and VPS/SPS/PPS arrays.
/// * `raw_mdat` - Raw length-prefixed HEVC slice bytes read from the item's `iloc` extents.
///
/// # Returns
/// A self-contained Annex-B `.h265` byte buffer ready to pass to Media Foundation.
///
/// # Errors
/// * [`HeifError::InvalidBox`] if `hvcc` is missing VPS/SPS/PPS, `nalu_length_size` is not
///   1/2/4, `raw_mdat` is empty, a NALU has zero length, or output size overflows `usize`.
/// * [`HeifError::UnexpectedEof`] if a length prefix or NALU payload extends past `raw_mdat`.
pub fn to_annex_b(hvcc: &HevcConfig, raw_mdat: &[u8]) -> Result<Vec<u8>> {
    if !hvcc.has_parameter_sets() {
        return Err(HeifError::InvalidBox {
            offset: 0,
            reason: "hvcC is missing required VPS, SPS, or PPS parameter sets",
        });
    }

    let length_size = usize::from(hvcc.nalu_length_size);
    if !matches!(length_size, 1 | 2 | 4) {
        return Err(HeifError::InvalidBox {
            offset: 0,
            reason: "hvcC nalu_length_size must be 1, 2, or 4",
        });
    }

    if raw_mdat.is_empty() {
        return Err(HeifError::InvalidBox {
            offset: 0,
            reason: "HEVC item payload is empty",
        });
    }

    // Pass 1: validate every parameter set and mdat NALU length & compute exact output size.
    let mut total_size: usize = 0;
    for nalu in hvcc
        .vps
        .iter()
        .chain(hvcc.sps.iter())
        .chain(hvcc.pps.iter())
    {
        if nalu.is_empty() {
            return Err(HeifError::InvalidBox {
                offset: 0,
                reason: "empty parameter set NALU in hvcC",
            });
        }
        total_size = total_size
            .checked_add(ANNEX_B_START_CODE.len())
            .and_then(|n| n.checked_add(nalu.len()))
            .ok_or(HeifError::InvalidBox {
                offset: 0,
                reason: "Annex-B parameter set size overflow",
            })?;
    }

    let mut pos: usize = 0;
    let mut slice_nalu_count: usize = 0;
    while pos < raw_mdat.len() {
        let (nalu_len, payload_start) = read_nalu_length(raw_mdat, pos, length_size)?;
        let payload_end = payload_start
            .checked_add(nalu_len)
            .filter(|&end| end <= raw_mdat.len())
            .ok_or(HeifError::UnexpectedEof {
                offset: u64::try_from(pos).unwrap_or(u64::MAX),
            })?;

        total_size = total_size
            .checked_add(ANNEX_B_START_CODE.len())
            .and_then(|n| n.checked_add(nalu_len))
            .ok_or(HeifError::InvalidBox {
                offset: u64::try_from(pos).unwrap_or(u64::MAX),
                reason: "Annex-B output size overflow",
            })?;

        pos = payload_end;
        slice_nalu_count = slice_nalu_count.saturating_add(1);
    }

    if slice_nalu_count == 0 {
        return Err(HeifError::InvalidBox {
            offset: 0,
            reason: "HEVC item payload contained zero NAL units",
        });
    }

    // Pass 2: emit start-code-framed VPS, SPS, PPS, and slice NALUs into exact-sized buffer.
    let mut out = Vec::with_capacity(total_size);
    for nalu in hvcc
        .vps
        .iter()
        .chain(hvcc.sps.iter())
        .chain(hvcc.pps.iter())
    {
        out.extend_from_slice(&ANNEX_B_START_CODE);
        out.extend_from_slice(nalu);
    }

    let mut write_pos: usize = 0;
    while write_pos < raw_mdat.len() {
        let (nalu_len, payload_start) = read_nalu_length(raw_mdat, write_pos, length_size)?;
        let payload_end = payload_start
            .checked_add(nalu_len)
            .ok_or(HeifError::UnexpectedEof {
                offset: u64::try_from(write_pos).unwrap_or(u64::MAX),
            })?;
        let nalu_payload =
            raw_mdat
                .get(payload_start..payload_end)
                .ok_or(HeifError::UnexpectedEof {
                    offset: u64::try_from(write_pos).unwrap_or(u64::MAX),
                })?;

        out.extend_from_slice(&ANNEX_B_START_CODE);
        out.extend_from_slice(nalu_payload);
        write_pos = payload_end;
    }

    Ok(out)
}

/// Reads a 1-, 2-, or 4-byte big-endian NALU length prefix starting at `pos`.
///
/// # Arguments
/// * `raw_mdat` - Raw length-prefixed HEVC item payload.
/// * `pos` - Byte index of the length prefix inside `raw_mdat`.
/// * `length_size` - Width of the prefix in bytes (`1`, `2`, or `4`, from `hvcC`).
///
/// # Returns
/// Tuple `(nalu_len, payload_start)` where `nalu_len` is the non-zero byte length
/// of the following NALU and `payload_start == pos + length_size`.
///
/// # Errors
/// * [`HeifError::UnexpectedEof`] if fewer than `length_size` bytes remain at `pos`.
/// * [`HeifError::InvalidBox`] if `length_size` is invalid, the decoded length is `0`,
///   or `nalu_len` exceeds `usize::MAX`.
fn read_nalu_length(raw_mdat: &[u8], pos: usize, length_size: usize) -> Result<(usize, usize)> {
    let offset = u64::try_from(pos).unwrap_or(u64::MAX);
    let len_end = pos
        .checked_add(length_size)
        .ok_or(HeifError::UnexpectedEof { offset })?;
    let len_bytes = raw_mdat
        .get(pos..len_end)
        .ok_or(HeifError::UnexpectedEof { offset })?;

    let nalu_len_u32 = match len_bytes {
        [b0] => u32::from(*b0),
        [b0, b1] => u32::from(u16::from_be_bytes([*b0, *b1])),
        [b0, b1, b2, b3] => u32::from_be_bytes([*b0, *b1, *b2, *b3]),
        _ => {
            return Err(HeifError::InvalidBox {
                offset,
                reason: "invalid NALU length prefix width",
            });
        }
    };

    if nalu_len_u32 == 0 {
        return Err(HeifError::InvalidBox {
            offset,
            reason: "zero-length NALU in HEVC item payload",
        });
    }

    let nalu_len = usize::try_from(nalu_len_u32).map_err(|_| HeifError::InvalidBox {
        offset,
        reason: "NALU length exceeds addressable memory",
    })?;

    Ok((nalu_len, len_end))
}

/// Extracts the 6-bit HEVC `nal_unit_type` from the first byte of a NALU payload
/// (excluding any Annex-B start code).
///
/// In ITU-T H.265 §7.3.1.2, the 2-byte NALU header places `nal_unit_type` in
/// bits 1..=6 of byte 0 (`(byte0 >> 1) & 0x3F`).
///
/// # Arguments
/// * `nalu` - Raw NALU payload slice starting at the 2-byte HEVC NALU header.
///
/// # Returns
/// `Some(nal_unit_type)` in `0..=63`, or `None` if `nalu` is empty.
#[must_use]
pub fn hevc_nal_unit_type(nalu: &[u8]) -> Option<u8> {
    nalu.first().map(|&b| (b >> 1) & 0x3F)
}

/// Returns a short human-readable label for common HEVC NAL unit types.
///
/// Useful for CLI inspection and diagnostic logging.
///
/// # Arguments
/// * `nal_type` - 6-bit HEVC `nal_unit_type` (e.g., `32` -> `"VPS"`, `19` -> `"IDR_W_RADL"`).
///
/// # Returns
/// Static string name for recognized NAL types, or `"OTHER"`.
#[must_use]
pub const fn hevc_nal_type_name(nal_type: u8) -> &'static str {
    match nal_type {
        0 => "TRAIL_N",
        1 => "TRAIL_R",
        19 => "IDR_W_RADL",
        20 => "IDR_N_LP",
        21 => "CRA_NUT",
        32 => "VPS",
        33 => "SPS",
        34 => "PPS",
        35 => "AUD",
        39 => "PREFIX_SEI",
        40 => "SUFFIX_SEI",
        _ => "OTHER",
    }
}

/// Summary of one NALU located inside an Annex-B bitstream by [`scan_annex_b_nalus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnnexBNaluInfo {
    /// Zero-based byte offset of the 4-byte `00 00 00 01` start code.
    pub start_code_offset: usize,
    /// 6-bit HEVC `nal_unit_type` extracted from the first byte after the start code.
    pub nal_unit_type: u8,
    /// Length of the NALU payload in bytes (excluding the 4-byte start code).
    pub payload_len: usize,
}

/// Scans an Annex-B bitstream framed with 4-byte `00 00 00 01` start codes
/// and returns metadata for each NALU.
///
/// Primarily used by `cli-harness` and unit tests to verify that VPS, SPS, PPS,
/// and IDR slices were emitted in the expected order.
///
/// # Arguments
/// * `bitstream` - Annex-B `.h265` byte slice to scan.
///
/// # Returns
/// Ordered `Vec<AnnexBNaluInfo>` describing every start-code-delimited NALU found.
#[must_use]
pub fn scan_annex_b_nalus(bitstream: &[u8]) -> Vec<AnnexBNaluInfo> {
    let mut start_positions = Vec::new();
    let mut i = 0usize;
    while let Some(window) = bitstream.get(i..i.saturating_add(4)) {
        if window == ANNEX_B_START_CODE {
            start_positions.push(i);
            i = i.saturating_add(4);
        } else {
            i = i.saturating_add(1);
        }
    }

    let mut infos = Vec::with_capacity(start_positions.len());
    for (idx, &start) in start_positions.iter().enumerate() {
        let payload_start = start.saturating_add(4);
        let payload_end = start_positions
            .get(idx.saturating_add(1))
            .copied()
            .unwrap_or(bitstream.len());
        if let Some(payload) = bitstream.get(payload_start..payload_end)
            && let Some(nal_type) = hevc_nal_unit_type(payload)
        {
            infos.push(AnnexBNaluInfo {
                start_code_offset: start,
                nal_unit_type: nal_type,
                payload_len: payload.len(),
            });
        }
    }
    infos
}

impl ParsedHeic {
    /// Reads an `hvc1` item's raw `mdat` bytes and converts them to an Annex-B `.h265` bitstream
    /// using the item's associated `hvcC` configuration record.
    ///
    /// Used both for single-image HEIC primary items, individual `grid` tiles, and
    /// embedded `thmb` thumbnails.
    ///
    /// # Arguments
    /// * `reader` - Seekable stream backing this parsed `.HEIC` file.
    /// * `item_id` - Numeric item ID from `iinf` / `iref` (e.g., a tile ID or `primary_item_id`).
    /// * `max_bytes` - Upper bound on raw item bytes read from `iloc` (DoS guard, e.g., [`MAX_HEVC_ITEM_BYTES`]).
    ///
    /// # Returns
    /// Complete Annex-B `.h265` bitstream (`VPS + SPS + PPS + slice NALUs`).
    ///
    /// # Errors
    /// * [`HeifError::InvalidBox`] if `item_id` has no `hvcC` property, no `iloc` entry,
    ///   exceeds `max_bytes`, or has malformed NALU framing.
    /// * [`HeifError::UnexpectedEof`] / [`HeifError::Io`] on stream read errors.
    pub fn extract_item_annex_b<R: Read + Seek>(
        &self,
        reader: &mut R,
        item_id: u32,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let hvcc = self.item_hvcc(item_id).ok_or(HeifError::InvalidBox {
            offset: 0,
            reason: "requested HEVC item has no associated hvcC property",
        })?;
        let raw_mdat = self.items.read_item_bytes(reader, item_id, max_bytes)?;
        to_annex_b(hvcc, &raw_mdat)
    }

    /// Extracts the embedded thumbnail (`thmb`) as a complete Annex-B `.h265` bitstream.
    ///
    /// iPhone `.HEIC` photos almost always include a small (~320x240) embedded `thmb`
    /// item that decodes in a few milliseconds without stitching the full 12MP/48MP grid.
    ///
    /// # Arguments
    /// * `reader` - Seekable stream backing this parsed `.HEIC` file.
    ///
    /// # Returns
    /// Complete Annex-B `.h265` bitstream for the thumbnail item (capped at [`MAX_HEVC_ITEM_BYTES`]).
    ///
    /// # Errors
    /// * [`HeifError::InvalidBox`] if this file has no embedded `thmb` item or its `hvcC`/`iloc` is invalid.
    /// * [`HeifError::UnexpectedEof`] / [`HeifError::Io`] on stream read errors.
    pub fn extract_thumbnail_annex_b<R: Read + Seek>(&self, reader: &mut R) -> Result<Vec<u8>> {
        let thumb_id = self.items.thumbnail_item_id.ok_or(HeifError::InvalidBox {
            offset: 0,
            reason: "HEIC file does not contain an embedded thmb thumbnail item",
        })?;
        self.extract_item_annex_b(reader, thumb_id, MAX_HEVC_ITEM_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::props::{HEVC_NAL_PPS, HEVC_NAL_SPS, HEVC_NAL_VPS};

    fn sample_hvcc(nalu_length_size: u8) -> HevcConfig {
        HevcConfig {
            general_profile_idc: 3,
            general_level_idc: 90,
            chroma_format_idc: 1,
            bit_depth_luma: 8,
            bit_depth_chroma: 8,
            nalu_length_size,
            vps: vec![vec![0x40, 0x01, 0x0C]], // (0x40 >> 1) & 0x3F = 32 (VPS)
            sps: vec![vec![0x42, 0x01, 0x01]], // (0x42 >> 1) & 0x3F = 33 (SPS)
            pps: vec![vec![0x44, 0x01, 0xC0]], // (0x44 >> 1) & 0x3F = 34 (PPS)
        }
    }

    #[test]
    fn converts_4byte_length_prefixed_nalus_to_annex_b() {
        let hvcc = sample_hvcc(4);
        let mut raw_mdat = Vec::new();
        // IDR_W_RADL NALU (type 19 -> first byte = (19 << 1) = 0x26)
        raw_mdat.extend_from_slice(&4u32.to_be_bytes());
        raw_mdat.extend_from_slice(&[0x26, 0x01, 0xAA, 0xBB]);
        // Second NALU (type 20 -> 0x28)
        raw_mdat.extend_from_slice(&2u32.to_be_bytes());
        raw_mdat.extend_from_slice(&[0x28, 0x01]);

        let annex_b = to_annex_b(&hvcc, &raw_mdat).unwrap();
        let expected: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, // VPS
            0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, // SPS
            0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC0, // PPS
            0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xAA, 0xBB, // IDR_W_RADL
            0x00, 0x00, 0x00, 0x01, 0x28, 0x01, // IDR_N_LP
        ];
        assert_eq!(annex_b, expected);

        let nalus = scan_annex_b_nalus(&annex_b);
        let types: Vec<u8> = nalus.iter().map(|n| n.nal_unit_type).collect();
        assert_eq!(types, vec![HEVC_NAL_VPS, HEVC_NAL_SPS, HEVC_NAL_PPS, 19, 20]);
    }

    #[test]
    fn supports_1byte_and_2byte_nalu_length_prefixes() {
        let hvcc2 = sample_hvcc(2);
        let raw2 = vec![0x00, 0x03, 0x26, 0x01, 0xFF];
        let out2 = to_annex_b(&hvcc2, &raw2).unwrap();
        assert!(out2.ends_with(&[0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xFF]));

        let hvcc1 = sample_hvcc(1);
        let raw1 = vec![0x02, 0x26, 0x01];
        let out1 = to_annex_b(&hvcc1, &raw1).unwrap();
        assert!(out1.ends_with(&[0x00, 0x00, 0x00, 0x01, 0x26, 0x01]));
    }

    #[test]
    fn rejects_corrupted_oversized_nalu_length() {
        let hvcc = sample_hvcc(4);
        // Claims 500 bytes, only 2 follow.
        let mut raw = Vec::new();
        raw.extend_from_slice(&500u32.to_be_bytes());
        raw.extend_from_slice(&[0x26, 0x01]);

        let err = to_annex_b(&hvcc, &raw).unwrap_err();
        assert!(matches!(err, HeifError::UnexpectedEof { offset: 0 }));
    }

    #[test]
    fn rejects_truncated_nalu_length_prefix() {
        let hvcc = sample_hvcc(4);
        let raw = vec![0x00, 0x00, 0x01]; // only 3 bytes for a 4-byte prefix
        let err = to_annex_b(&hvcc, &raw).unwrap_err();
        assert!(matches!(err, HeifError::UnexpectedEof { offset: 0 }));
    }

    #[test]
    fn rejects_zero_length_nalu() {
        let hvcc = sample_hvcc(4);
        let raw = vec![0x00, 0x00, 0x00, 0x00];
        let err = to_annex_b(&hvcc, &raw).unwrap_err();
        assert!(matches!(err, HeifError::InvalidBox { offset: 0, .. }));
    }

    #[test]
    fn rejects_hvcc_missing_parameter_sets() {
        let mut hvcc = sample_hvcc(4);
        hvcc.pps.clear();
        let raw = vec![0x00, 0x00, 0x00, 0x02, 0x26, 0x01];
        let err = to_annex_b(&hvcc, &raw).unwrap_err();
        assert!(matches!(err, HeifError::InvalidBox { .. }));
    }
}
