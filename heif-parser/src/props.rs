//! Image property container (`ipco`), association (`ipma`), and `hvcC` parser.
//!
//! # Role in the Pipeline
//! In ISO/IEC 23008-12 (HEIF), image attributes are stored once in `ipco` (a
//! 1-based list of property boxes) and linked to one or more items via `ipma`
//! (so 48 identical tiles can all point to a single shared `hvcC` and `ispe`).
//!
//! This module resolves `iprp` -> `ipco` + `ipma` to extract per-item:
//! - `ispe`: Spatial extents (coded/cropped display width & height before rotation).
//! - `irot`: Counter-clockwise 90° rotation (`0°`, `90°`, `180°`, `270°`).
//! - `imir`: Mirror transform axis (horizontal or vertical flip).
//! - `hvcC`: ISO/IEC 14496-15 HEVC Decoder Configuration Record (`nalu_length_size`
//!   and out-of-band VPS/SPS/PPS NAL unit arrays needed by [`crate::annexb`]).

use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Seek};

use crate::boxes::{BoxHeader, BoxNode, FourCC, parse_box_tree, read_full_box_header, stream_len};
use crate::error::{HeifError, Result};
use crate::items::{ByteReader, HeifItemTable, parse_item_table_from_tree, read_box_payload};

/// Maximum metadata box size read into memory for property boxes (16 MiB).
const MAX_PROP_BOX_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of `ipma` entries accepted to prevent memory exhaustion.
const MAX_IPMA_ENTRIES: usize = 65_536;

/// HEVC NAL unit type for Video Parameter Set (VPS).
pub const HEVC_NAL_VPS: u8 = 32;
/// HEVC NAL unit type for Sequence Parameter Set (SPS).
pub const HEVC_NAL_SPS: u8 = 33;
/// HEVC NAL unit type for Picture Parameter Set (PPS).
pub const HEVC_NAL_PPS: u8 = 34;

/// Pixel dimensions (`width x height`) parsed from an `ispe` property or `grid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dimensions {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl fmt::Display for Dimensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

/// Counter-clockwise rotation angle from an `irot` property (ISO/IEC 23008-12 §6.5.10).
///
/// Note that HEIF `irot` is defined **counter-clockwise**, whereas Windows Media
/// Foundation's `MF_MT_VIDEO_ROTATION` (used for `.MOV`) is **clockwise**:
/// a portrait iPhone photo stored landscape with `irot = 3` (270° CCW) is
/// equivalent to a 90° clockwise rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    /// No rotation (`0°`).
    #[default]
    Deg0,
    /// `90°` counter-clockwise (`270°` clockwise).
    Deg90Ccw,
    /// `180°` rotation.
    Deg180,
    /// `270°` counter-clockwise (`90°` clockwise; typical iPhone portrait photo).
    Deg270Ccw,
}

impl Rotation {
    /// Returns the counter-clockwise rotation angle in degrees (`0`, `90`, `180`, or `270`).
    ///
    /// # Returns
    /// Exact integer angle in degrees.
    #[must_use]
    pub const fn ccw_degrees(self) -> u16 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90Ccw => 90,
            Self::Deg180 => 180,
            Self::Deg270Ccw => 270,
        }
    }

    /// Returns `true` if this rotation swaps image width and height (`90°` or `270°`).
    ///
    /// # Returns
    /// `true` for [`Rotation::Deg90Ccw`] and [`Rotation::Deg270Ccw`], `false` otherwise.
    #[must_use]
    pub const fn swaps_axes(self) -> bool {
        matches!(self, Self::Deg90Ccw | Self::Deg270Ccw)
    }
}

impl fmt::Display for Rotation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}° CCW", self.ccw_degrees())
    }
}

/// Mirror operation from an `imir` property (ISO/IEC 23008-12:2022 §6.5.12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorAxis {
    /// `axis == 0`: flip top-to-bottom (across the horizontal center axis).
    TopToBottom,
    /// `axis == 1`: flip left-to-right (across the vertical center axis, e.g., front camera mirror).
    LeftToRight,
}

impl fmt::Display for MirrorAxis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TopToBottom => f.write_str("top-to-bottom (axis=0)"),
            Self::LeftToRight => f.write_str("left-to-right (axis=1)"),
        }
    }
}

/// Ordered geometric transform applied to an item (preserved in `ipma` declaration order).
///
/// ISO/IEC 23008-12 mandates applying `irot` and `imir` in the exact order they
/// appear in `ipma`, because rotation and mirroring do not commute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformOp {
    /// Counter-clockwise rotation (`irot`).
    Rotate(Rotation),
    /// Axis flip (`imir`).
    Mirror(MirrorAxis),
}

/// Parsed ISO/IEC 14496-15 `HEVCDecoderConfigurationRecord` (`hvcC`).
///
/// Carries the HEVC profile/bit-depth metadata, the NALU length-prefix size used
/// inside `mdat`, and the out-of-band VPS/SPS/PPS parameter sets that
/// [`crate::to_annex_b`] prepends before feeding frames to Media Foundation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HevcConfig {
    /// HEVC profile IDC (`1` = Main, `2` = Main 10, `3` = Main Still Picture).
    pub general_profile_idc: u8,
    /// HEVC level IDC (`value / 30` = level number, e.g., `93` = Level 3.1).
    pub general_level_idc: u8,
    /// Chroma subsampling format IDC (`1` = 4:2:0).
    pub chroma_format_idc: u8,
    /// Luma sample bit depth (`8` or `10`).
    pub bit_depth_luma: u8,
    /// Chroma sample bit depth (`8` or `10`).
    pub bit_depth_chroma: u8,
    /// Byte length of each NALU size prefix in `mdat` (`lengthSizeMinusOne + 1`, typically `4`).
    pub nalu_length_size: u8,
    /// Extracted VPS (NAL type 32) payloads (raw NALU bytes without start codes).
    pub vps: Vec<Vec<u8>>,
    /// Extracted SPS (NAL type 33) payloads (raw NALU bytes without start codes).
    pub sps: Vec<Vec<u8>>,
    /// Extracted PPS (NAL type 34) payloads (raw NALU bytes without start codes).
    pub pps: Vec<Vec<u8>>,
}

impl HevcConfig {
    /// Returns `true` if at least one VPS, SPS, and PPS parameter set was extracted.
    ///
    /// Media Foundation requires all three parameter sets to initialize HEVC decoding.
    #[must_use]
    pub fn has_parameter_sets(&self) -> bool {
        !self.vps.is_empty() && !self.sps.is_empty() && !self.pps.is_empty()
    }
}

/// A single entry inside `ipco` (stored in a `Vec` to preserve 1-based `ipma` indexing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemProperty {
    /// Spatial extents (`ispe`) — coded/cropped width and height.
    Ispe(Dimensions),
    /// Counter-clockwise rotation (`irot`).
    Irot(Rotation),
    /// Mirror flip (`imir`).
    Imir(MirrorAxis),
    /// HEVC decoder configuration record (`hvcC`).
    HvcC(HevcConfig),
    /// Unparsed/informational property box (e.g., `colr`, `pixi`) kept as a placeholder
    /// so 1-based `ipma` property indices remain aligned.
    Other(FourCC),
}

/// Resolved properties associated with a specific item ID via `ipma`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemProperties {
    /// Spatial extents (`ispe`) before rotation/mirror.
    pub ispe: Option<Dimensions>,
    /// Last associated rotation angle (`irot`), if present.
    pub irot: Option<Rotation>,
    /// Last associated mirror axis (`imir`), if present.
    pub imir: Option<MirrorAxis>,
    /// Ordered list of geometric transforms (`irot`, `imir`) as listed in `ipma`.
    pub transforms: Vec<TransformOp>,
    /// HEVC decoder configuration (`hvcC`), if present on this item.
    pub hvcc: Option<HevcConfig>,
}

/// Complete parsed `.HEIC` container metadata (item directory + resolved properties).
///
/// This is the primary output of [`parse_heic`] and is passed directly into
/// `mf-decoder` (`decode_heic_thumbnail_from_parsed` / `decode_heic_full_from_parsed`)
/// so container metadata is parsed only once per file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHeic {
    /// Verified item directory, grid layout, thumbnail ID, and `iloc` ranges.
    pub items: HeifItemTable,
    /// 1-based property table parsed from `ipco` (index `k` maps to `ipco[k - 1]`).
    pub ipco: Vec<ItemProperty>,
    /// Map of `item_id -> ItemProperties` resolved from `ipma`.
    pub item_properties: HashMap<u32, ItemProperties>,
}

impl ParsedHeic {
    /// Returns the resolved properties attached to the primary image item.
    ///
    /// # Returns
    /// `Some(&ItemProperties)` if `ipma` associated any properties with `primary_item_id`.
    #[must_use]
    pub fn primary_properties(&self) -> Option<&ItemProperties> {
        self.item_properties.get(&self.items.primary_item_id)
    }

    /// Returns the pre-rotation coded/cropped display dimensions (`ispe`, or `grid` output size).
    ///
    /// # Returns
    /// Pre-rotation [`Dimensions`], or `None` if neither `ispe` nor `primary_grid` exists.
    #[must_use]
    pub fn coded_dimensions(&self) -> Option<Dimensions> {
        if let Some(ispe) = self.primary_properties().and_then(|p| p.ispe) {
            return Some(ispe);
        }
        self.items.primary_grid.as_ref().map(|g| Dimensions {
            width: g.output_width,
            height: g.output_height,
        })
    }

    /// Returns the final upright display dimensions after applying `irot` (`90°`/`270°` swaps W/H).
    ///
    /// Used by WIC (`IWICBitmapFrameDecode::GetSize`) to report the upright image size
    /// before pixels are even decoded.
    ///
    /// # Returns
    /// Upright [`Dimensions`], or `None` if [`Self::coded_dimensions`] is unavailable.
    #[must_use]
    pub fn display_dimensions(&self) -> Option<Dimensions> {
        let coded = self.coded_dimensions()?;
        let rot = self
            .primary_properties()
            .and_then(|p| p.irot)
            .unwrap_or_default();
        if rot.swaps_axes() {
            Some(Dimensions {
                width: coded.height,
                height: coded.width,
            })
        } else {
            Some(coded)
        }
    }

    /// Returns the tile dimensions (`ispe`) of the first tile if the primary image is a `grid`.
    ///
    /// Used by the grid stitcher to pre-configure the Media Foundation HEVC MFT with
    /// the exact tile resolution (typically 512x512 on iPhone photos).
    ///
    /// # Returns
    /// `Some(Dimensions)` for tiled grid images, or `None` for single-item HEIC files.
    #[must_use]
    pub fn primary_tile_dimensions(&self) -> Option<Dimensions> {
        let first_tile_id = self
            .items
            .primary_grid
            .as_ref()
            .and_then(|g| g.tile_item_ids.first().copied())?;
        self.item_properties.get(&first_tile_id)?.ispe
    }

    /// Returns the `hvcC` configuration for the primary image's HEVC data.
    ///
    /// For a `grid` primary item, `hvcC` lives on the child tile items rather than on
    /// the `grid` item itself, so this returns the first tile's `hvcC`. For single-image
    /// HEIC files, it returns the primary item's `hvcC`.
    ///
    /// # Returns
    /// Borrowed [`HevcConfig`] reference if present.
    #[must_use]
    pub fn primary_hvcc(&self) -> Option<&HevcConfig> {
        let target_id = match &self.items.primary_grid {
            Some(grid) => grid.tile_item_ids.first().copied()?,
            None => self.items.primary_item_id,
        };
        self.item_properties.get(&target_id)?.hvcc.as_ref()
    }

    /// Returns the resolved properties of the embedded thumbnail (`thmb`) item, if present.
    ///
    /// # Returns
    /// `Some(&ItemProperties)` for the thumbnail item (carrying its `ispe`, `irot`, and `hvcC`).
    #[must_use]
    pub fn thumbnail_properties(&self) -> Option<&ItemProperties> {
        let thumb_id = self.items.thumbnail_item_id?;
        self.item_properties.get(&thumb_id)
    }

    /// Returns the `hvcC` configuration for an arbitrary `hvc1` item ID.
    ///
    /// # Arguments
    /// * `item_id` - Numeric item ID (e.g., a tile ID or thumbnail ID).
    ///
    /// # Returns
    /// Borrowed [`HevcConfig`] if `item_id` has an associated `hvcC` property.
    #[must_use]
    pub fn item_hvcc(&self, item_id: u32) -> Option<&HevcConfig> {
        self.item_properties.get(&item_id)?.hvcc.as_ref()
    }
}

/// Parses the complete `.HEIC` container metadata (box tree, item table, and `iprp` properties).
///
/// Main entry point for `heif-parser`. Only reads metadata boxes (typically a few KB);
/// pixel payloads remain unread in `reader` until extracted via
/// [`ParsedHeic::extract_thumbnail_annex_b`] or [`ParsedHeic::extract_item_annex_b`].
///
/// # Arguments
/// * `reader` - Seekable stream positioned anywhere (rewound internally via `parse_box_tree`).
///
/// # Returns
/// Fully validated [`ParsedHeic`] metadata structure.
///
/// # Errors
/// Propagates [`HeifError`] if the stream is not a valid HEIF/HEIC container, has
/// out-of-bounds `iloc` ranges, or contains malformed `ipco`/`ipma`/`hvcC` boxes.
pub fn parse_heic<R: Read + Seek>(reader: &mut R) -> Result<ParsedHeic> {
    let file_len = stream_len(reader)?;
    let tree = parse_box_tree(reader)?;
    let items = parse_item_table_from_tree(reader, &tree, file_len)?;

    let meta_node = tree
        .iter()
        .find(|n| n.header.box_type == FourCC::META)
        .ok_or(HeifError::InvalidBox {
            offset: 0,
            reason: "missing required meta box",
        })?;

    let (ipco, item_properties) = match meta_node
        .children
        .iter()
        .find(|n| n.header.box_type == FourCC::IPRP)
    {
        Some(iprp_node) => parse_iprp(reader, iprp_node)?,
        None => (Vec::new(), HashMap::new()),
    };

    Ok(ParsedHeic {
        items,
        ipco,
        item_properties,
    })
}

/// Parses the `iprp` container: builds the ordered `ipco` table, then applies all
/// `ipma` association boxes to populate `item_properties`.
///
/// # Returns
/// Tuple `(ipco, item_properties)`.
///
/// # Errors
/// Returns [`HeifError::InvalidBox`] if `ipco` is missing or any `ipma` index is out of bounds.
fn parse_iprp<R: Read + Seek>(
    reader: &mut R,
    iprp_node: &BoxNode,
) -> Result<(Vec<ItemProperty>, HashMap<u32, ItemProperties>)> {
    let ipco_node = iprp_node
        .children
        .iter()
        .find(|n| n.header.box_type == FourCC::IPCO)
        .ok_or(HeifError::InvalidBox {
            offset: iprp_node.header.offset,
            reason: "iprp container is missing ipco box",
        })?;

    let mut ipco = Vec::with_capacity(ipco_node.children.len());
    for child in &ipco_node.children {
        let prop = parse_property_box(reader, &child.header)?;
        ipco.push(prop);
    }

    let mut item_properties: HashMap<u32, ItemProperties> = HashMap::new();
    for child in &iprp_node.children {
        if child.header.box_type == FourCC::IPMA {
            parse_ipma(reader, &child.header, &ipco, &mut item_properties)?;
        }
    }

    Ok((ipco, item_properties))
}

/// Dispatches a single child box inside `ipco` to its typed parser (`ispe`, `irot`,
/// `imir`, `hvcC`) or preserves unrecognized types as [`ItemProperty::Other`].
fn parse_property_box<R: Read + Seek>(
    reader: &mut R,
    header: &BoxHeader,
) -> Result<ItemProperty> {
    match header.box_type {
        FourCC::ISPE => Ok(ItemProperty::Ispe(parse_ispe(reader, header)?)),
        FourCC::IROT => Ok(ItemProperty::Irot(parse_irot(reader, header)?)),
        FourCC::IMIR => Ok(ItemProperty::Imir(parse_imir(reader, header)?)),
        FourCC::HVCC => Ok(ItemProperty::HvcC(parse_hvcc(reader, header)?)),
        other => Ok(ItemProperty::Other(other)),
    }
}

/// Parses an `ispe` (Image Spatial Extents) FullBox v0 into non-zero [`Dimensions`].
fn parse_ispe<R: Read + Seek>(reader: &mut R, header: &BoxHeader) -> Result<Dimensions> {
    let fb = read_full_box_header(reader, header)?;
    if fb.version != 0 {
        return Err(HeifError::UnsupportedFormat(
            "unsupported ispe box version (expected 0)",
        ));
    }
    let payload = read_box_payload(reader, header, MAX_PROP_BOX_BYTES)?;
    let mut cur = ByteReader::new(&payload, header.payload_offset());
    let _ = cur.read_bytes(4)?; // FullBox header
    let width = cur.read_u32_be()?;
    let height = cur.read_u32_be()?;
    if width == 0 || height == 0 {
        return Err(HeifError::InvalidBox {
            offset: header.offset,
            reason: "ispe width and height must be non-zero",
        });
    }
    Ok(Dimensions { width, height })
}

/// Parses a 1-byte `irot` (Image Rotation) box; the lower 2 bits encode `angle * 90°` CCW.
fn parse_irot<R: Read + Seek>(reader: &mut R, header: &BoxHeader) -> Result<Rotation> {
    let payload = read_box_payload(reader, header, MAX_PROP_BOX_BYTES)?;
    let mut cur = ByteReader::new(&payload, header.payload_offset());
    let byte = cur.read_u8()?;
    let rot = match byte & 0x03 {
        0 => Rotation::Deg0,
        1 => Rotation::Deg90Ccw,
        2 => Rotation::Deg180,
        _ => Rotation::Deg270Ccw,
    };
    Ok(rot)
}

/// Parses a 1-byte `imir` (Image Mirror) box; bit 0 selects top-to-bottom (`0`) or left-to-right (`1`).
fn parse_imir<R: Read + Seek>(reader: &mut R, header: &BoxHeader) -> Result<MirrorAxis> {
    let payload = read_box_payload(reader, header, MAX_PROP_BOX_BYTES)?;
    let mut cur = ByteReader::new(&payload, header.payload_offset());
    let byte = cur.read_u8()?;
    let axis = if (byte & 0x01) == 0 {
        MirrorAxis::TopToBottom
    } else {
        MirrorAxis::LeftToRight
    };
    Ok(axis)
}

/// Reads an `hvcC` box payload from `reader` and parses it via [`parse_hvcc_bytes`].
fn parse_hvcc<R: Read + Seek>(reader: &mut R, header: &BoxHeader) -> Result<HevcConfig> {
    let payload = read_box_payload(reader, header, MAX_PROP_BOX_BYTES)?;
    parse_hvcc_bytes(&payload, header.payload_offset())
}

/// Parses an ISO/IEC 14496-15 `HEVCDecoderConfigurationRecord` byte slice.
///
/// Extracts profile/level/chroma/bit-depth metadata, the 1/2/4-byte NALU length-prefix
/// width (`lengthSizeMinusOne + 1`), and all VPS (type 32), SPS (type 33), and PPS
/// (type 34) NAL units from the configuration's NALU arrays.
///
/// # Arguments
/// * `payload` - Raw `hvcC` payload bytes (starting at `configurationVersion`).
/// * `base_offset` - Absolute file offset of `payload[0]`, attached to any error diagnostics.
///
/// # Returns
/// Populated [`HevcConfig`].
///
/// # Errors
/// * [`HeifError::UnsupportedFormat`] if `configurationVersion != 1`.
/// * [`HeifError::InvalidBox`] if `nalu_length_size` is not `1`, `2`, or `4`.
/// * [`HeifError::UnexpectedEof`] if `payload` is truncated before all NALU arrays finish.
pub fn parse_hvcc_bytes(payload: &[u8], base_offset: u64) -> Result<HevcConfig> {
    let mut cur = ByteReader::new(payload, base_offset);

    let config_version = cur.read_u8()?;
    if config_version != 1 {
        return Err(HeifError::UnsupportedFormat(
            "unsupported hvcC configurationVersion (expected 1)",
        ));
    }

    let profile_byte = cur.read_u8()?;
    let general_profile_idc = profile_byte & 0x1F;
    let _profile_compat_flags = cur.read_u32_be()?;
    let _constraint_indicator = cur.read_bytes(6)?;
    let general_level_idc = cur.read_u8()?;
    let _min_spatial_seg = cur.read_u16_be()?;
    let _parallelism_type = cur.read_u8()?;
    let chroma_format_idc = cur.read_u8()? & 0x03;
    let bit_depth_luma = (cur.read_u8()? & 0x07).saturating_add(8);
    let bit_depth_chroma = (cur.read_u8()? & 0x07).saturating_add(8);
    let _avg_frame_rate = cur.read_u16_be()?;

    let length_byte = cur.read_u8()?;
    let nalu_length_size = (length_byte & 0x03).saturating_add(1);
    if !matches!(nalu_length_size, 1 | 2 | 4) {
        return Err(HeifError::InvalidBox {
            offset: cur.current_offset(),
            reason: "hvcC nalu_length_size must be 1, 2, or 4 bytes",
        });
    }

    let num_arrays = cur.read_u8()?;
    let mut vps = Vec::new();
    let mut sps = Vec::new();
    let mut pps = Vec::new();

    for _ in 0..num_arrays {
        let array_header = cur.read_u8()?;
        let nal_unit_type = array_header & 0x3F;
        let num_nalus = cur.read_u16_be()?;

        for _ in 0..num_nalus {
            let nal_len = usize::from(cur.read_u16_be()?);
            let nal_bytes = cur.read_bytes(nal_len)?;
            match nal_unit_type {
                HEVC_NAL_VPS => vps.push(nal_bytes.to_vec()),
                HEVC_NAL_SPS => sps.push(nal_bytes.to_vec()),
                HEVC_NAL_PPS => pps.push(nal_bytes.to_vec()),
                _ => {}
            }
        }
    }

    Ok(HevcConfig {
        general_profile_idc,
        general_level_idc,
        chroma_format_idc,
        bit_depth_luma,
        bit_depth_chroma,
        nalu_length_size,
        vps,
        sps,
        pps,
    })
}

/// Parses an `ipma` (Item Property Association) FullBox and merges resolved
/// properties from `ipco` into `out` (keyed by `item_id`).
///
/// Handles both 7-bit (`flags & 1 == 0`) and 15-bit (`flags & 1 != 0`) property
/// indices, as well as v0 (`u16`) and v1+ (`u32`) item IDs. The top bit of each
/// index is the `essential` flag and is masked off before 1-based lookup into `ipco`.
///
/// # Arguments
/// * `reader` - Seekable input stream.
/// * `header` - Validated `ipma` [`BoxHeader`].
/// * `ipco` - Slice of properties parsed from the sibling `ipco` box.
/// * `out` - Accumulator map of `item_id -> ItemProperties`.
///
/// # Errors
/// Returns [`HeifError::InvalidBox`] if `entry_count` exceeds `MAX_IPMA_ENTRIES` or
/// any 1-based property index is out of bounds for `ipco`.
fn parse_ipma<R: Read + Seek>(
    reader: &mut R,
    header: &BoxHeader,
    ipco: &[ItemProperty],
    out: &mut HashMap<u32, ItemProperties>,
) -> Result<()> {
    let fb = read_full_box_header(reader, header)?;
    let payload = read_box_payload(reader, header, MAX_PROP_BOX_BYTES)?;
    let mut cur = ByteReader::new(&payload, header.payload_offset());
    let _ = cur.read_bytes(4)?; // FullBox header

    let large_index = (fb.flags_u32() & 1) != 0;
    let entry_count = usize::try_from(cur.read_u32_be()?).map_err(|_| HeifError::InvalidBox {
        offset: cur.current_offset(),
        reason: "ipma entry_count exceeds addressable memory",
    })?;
    if entry_count > MAX_IPMA_ENTRIES {
        return Err(HeifError::InvalidBox {
            offset: cur.current_offset(),
            reason: "ipma entry_count exceeds safety limit",
        });
    }

    for _ in 0..entry_count {
        let item_id = if fb.version < 1 {
            u32::from(cur.read_u16_be()?)
        } else {
            cur.read_u32_be()?
        };

        let assoc_count = cur.read_u8()?;
        let entry = out.entry(item_id).or_default();

        for _ in 0..assoc_count {
            let prop_index_1based: u16 = if large_index {
                cur.read_u16_be()? & 0x7FFF
            } else {
                u16::from(cur.read_u8()? & 0x7F)
            };

            // Index 0 means "not associated with any property" per ISO/IEC 23008-12 §9.3.2.
            let Some(zero_based) = usize::from(prop_index_1based).checked_sub(1) else {
                continue;
            };

            let prop = ipco.get(zero_based).ok_or(HeifError::InvalidBox {
                offset: cur.current_offset(),
                reason: "ipma property index out of bounds for ipco",
            })?;

            match prop {
                ItemProperty::Ispe(dims) => entry.ispe = Some(*dims),
                ItemProperty::Irot(rot) => {
                    entry.irot = Some(*rot);
                    entry.transforms.push(TransformOp::Rotate(*rot));
                }
                ItemProperty::Imir(axis) => {
                    entry.imir = Some(*axis);
                    entry.transforms.push(TransformOp::Mirror(*axis));
                }
                ItemProperty::HvcC(cfg) => entry.hvcc = Some(cfg.clone()),
                ItemProperty::Other(_) => {}
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(8 + payload.len()).unwrap();
        let mut buf = Vec::with_capacity(8 + payload.len());
        buf.extend_from_slice(&size.to_be_bytes());
        buf.extend_from_slice(fourcc);
        buf.extend_from_slice(payload);
        buf
    }

    fn make_full_box(fourcc: &[u8; 4], version: u8, flags: [u8; 3], body: &[u8]) -> Vec<u8> {
        let mut payload = Vec::with_capacity(4 + body.len());
        payload.push(version);
        payload.extend_from_slice(&flags);
        payload.extend_from_slice(body);
        make_box(fourcc, &payload)
    }

    fn make_minimal_hvcc() -> Vec<u8> {
        let mut buf = vec![0u8; 23];
        buf[0] = 1; // configurationVersion = 1
        buf[1] = 1; // Main profile (idc=1)
        buf[12] = 93; // Level 3.1
        buf[16] = 0xFD; // chromaFormat = 1 (4:2:0)
        buf[17] = 0xF8; // bitDepthLumaMinus8 = 0 -> 8-bit
        buf[18] = 0xF8; // bitDepthChromaMinus8 = 0 -> 8-bit
        buf[21] = 0x03; // lengthSizeMinusOne = 3 -> 4-byte NALU lengths
        buf[22] = 3; // numOfArrays = 3 (VPS, SPS, PPS)

        // VPS (type 32)
        buf.push(0x80 | HEVC_NAL_VPS);
        buf.extend_from_slice(&1u16.to_be_bytes());
        buf.extend_from_slice(&3u16.to_be_bytes());
        buf.extend_from_slice(&[0x40, 0x01, 0xAA]);

        // SPS (type 33)
        buf.push(0x80 | HEVC_NAL_SPS);
        buf.extend_from_slice(&1u16.to_be_bytes());
        buf.extend_from_slice(&3u16.to_be_bytes());
        buf.extend_from_slice(&[0x42, 0x01, 0xBB]);

        // PPS (type 34)
        buf.push(0x80 | HEVC_NAL_PPS);
        buf.extend_from_slice(&1u16.to_be_bytes());
        buf.extend_from_slice(&2u16.to_be_bytes());
        buf.extend_from_slice(&[0x44, 0x01]);

        buf
    }

    #[test]
    fn parses_hvcc_length_size_and_parameter_sets() {
        let raw = make_minimal_hvcc();
        let cfg = parse_hvcc_bytes(&raw, 0).unwrap();

        assert_eq!(cfg.general_profile_idc, 1);
        assert_eq!(cfg.general_level_idc, 93);
        assert_eq!(cfg.chroma_format_idc, 1);
        assert_eq!(cfg.bit_depth_luma, 8);
        assert_eq!(cfg.bit_depth_chroma, 8);
        assert_eq!(cfg.nalu_length_size, 4);
        assert!(cfg.has_parameter_sets());
        assert_eq!(cfg.vps, vec![vec![0x40, 0x01, 0xAA]]);
        assert_eq!(cfg.sps, vec![vec![0x42, 0x01, 0xBB]]);
        assert_eq!(cfg.pps, vec![vec![0x44, 0x01]]);
    }

    #[test]
    fn parses_ipco_ipma_and_computes_rotated_display_dimensions() {
        let ftyp = make_box(b"ftyp", b"heic\x00\x00\x00\x00mif1heic");
        let hdlr = make_full_box(b"hdlr", 0, [0, 0, 0], b"\x00\x00\x00\x00pict\x00\x00\x00\x00");
        let pitm = make_full_box(b"pitm", 0, [0, 0, 0], &1u16.to_be_bytes());

        let infe1 = make_full_box(b"infe", 2, [0, 0, 0], b"\x00\x01\x00\x00hvc1\x00");
        let mut iinf_body = Vec::new();
        iinf_body.extend_from_slice(&1u16.to_be_bytes());
        iinf_body.extend_from_slice(&infe1);
        let iinf = make_full_box(b"iinf", 0, [0, 0, 0], &iinf_body);

        // ipco: #1=colr (other), #2=ispe (4032x3024), #3=irot (270 CCW = 3), #4=imir (1), #5=hvcC
        let colr = make_box(b"colr", b"nclx\x00\x01\x00\x01\x00\x01\x80");
        let mut ispe_body = Vec::new();
        ispe_body.extend_from_slice(&4032u32.to_be_bytes());
        ispe_body.extend_from_slice(&3024u32.to_be_bytes());
        let ispe = make_full_box(b"ispe", 0, [0, 0, 0], &ispe_body);
        let irot = make_box(b"irot", &[3]); // 270 deg CCW
        let imir = make_box(b"imir", &[1]); // LeftToRight
        let hvcc = make_box(b"hvcC", &make_minimal_hvcc());

        let mut ipco_body = Vec::new();
        ipco_body.extend_from_slice(&colr);
        ipco_body.extend_from_slice(&ispe);
        ipco_body.extend_from_slice(&irot);
        ipco_body.extend_from_slice(&imir);
        ipco_body.extend_from_slice(&hvcc);
        let ipco = make_box(b"ipco", &ipco_body);

        // ipma v0, 7-bit indices: item 1 -> [#2 (ispe), #3 (irot, essential), #4 (imir), #5 (hvcC)]
        let mut ipma_body = Vec::new();
        ipma_body.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
        ipma_body.extend_from_slice(&1u16.to_be_bytes()); // item_id = 1
        ipma_body.push(4); // 4 associations
        ipma_body.push(2);
        ipma_body.push(0x80 | 3);
        ipma_body.push(4);
        ipma_body.push(0x80 | 5);
        let ipma = make_full_box(b"ipma", 0, [0, 0, 0], &ipma_body);

        let mut iprp_body = Vec::new();
        iprp_body.extend_from_slice(&ipco);
        iprp_body.extend_from_slice(&ipma);
        let iprp = make_box(b"iprp", &iprp_body);

        let build_iloc = |mdat_offset: u32| -> Vec<u8> {
            let mut body = Vec::new();
            body.push(0x44);
            body.push(0x00);
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&0u16.to_be_bytes());
            body.extend_from_slice(&0u16.to_be_bytes());
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&mdat_offset.to_be_bytes());
            body.extend_from_slice(&4u32.to_be_bytes());
            make_full_box(b"iloc", 1, [0, 0, 0], &body)
        };

        let dummy_iloc = build_iloc(0);
        let meta_size = 12 + hdlr.len() + pitm.len() + iinf.len() + iprp.len() + dummy_iloc.len();
        let mdat_payload_offset = u32::try_from(ftyp.len() + meta_size + 8).unwrap();
        let iloc = build_iloc(mdat_payload_offset);

        let mut meta_body = Vec::new();
        meta_body.extend_from_slice(&hdlr);
        meta_body.extend_from_slice(&pitm);
        meta_body.extend_from_slice(&iinf);
        meta_body.extend_from_slice(&iprp);
        meta_body.extend_from_slice(&iloc);
        let meta = make_full_box(b"meta", 0, [0, 0, 0], &meta_body);
        let mdat = make_box(b"mdat", b"DATA");

        let mut file = Vec::new();
        file.extend_from_slice(&ftyp);
        file.extend_from_slice(&meta);
        file.extend_from_slice(&mdat);

        let parsed = parse_heic(&mut Cursor::new(file)).unwrap();
        assert_eq!(
            parsed.coded_dimensions(),
            Some(Dimensions {
                width: 4032,
                height: 3024
            })
        );
        assert_eq!(
            parsed.display_dimensions(),
            Some(Dimensions {
                width: 3024,
                height: 4032
            })
        );
        let props = parsed.primary_properties().unwrap();
        assert_eq!(props.irot, Some(Rotation::Deg270Ccw));
        assert_eq!(props.imir, Some(MirrorAxis::LeftToRight));
        assert!(parsed.primary_hvcc().unwrap().has_parameter_sets());
    }
}
