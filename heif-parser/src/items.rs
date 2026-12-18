//! Item directory, location (`iloc`), reference (`iref`), and `grid` payload parser.
//!
//! # Role in the Pipeline
//! After [`crate::boxes`] walks the raw ISO-BMFF container tree, this module
//! interprets the metadata tables inside `meta` so callers know **what** items
//! exist, **how** they relate, and **where** their raw bytes live in the file:
//! - `ftyp`: HEIF/HEIC brand validation (`heic`, `heix`, `mif1`, etc.).
//! - `pitm`: Primary Item ID (v0 `u16` and v1 `u32`).
//! - `iinf` / `infe`: Item ID -> [`FourCC`] type (`grid`, `hvc1`, `Exif`, `mime`).
//! - `iref`: Directed links (`dimg` grid tiles, `thmb` embedded thumbnail, v0/v1).
//! - `iloc`: Bounds-verified file or `idat` byte extents (v0/v1/v2, nibble widths).
//! - `grid`: ISO/IEC 23008-12 tile layout (`rows`, `columns`, `output_width`, `output_height`).

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};

use crate::boxes::{
    BoxHeader, BoxNode, FourCC, FullBoxHeader, parse_box_tree, read_full_box_header, stream_len,
};
use crate::error::{HeifError, Result};

/// Maximum metadata box payload read into memory (16 MiB) to guard against hostile inputs.
const MAX_META_BOX_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of items accepted in `iloc` / `iinf` to prevent memory exhaustion.
const MAX_ITEM_COUNT: usize = 65_536;
/// Maximum `grid` descriptor payload size in bytes (`12` bytes for 32-bit dimensions).
const MAX_GRID_PAYLOAD_BYTES: usize = 64;

const BRAND_HEIC: FourCC = FourCC::new(*b"heic");
const BRAND_HEIX: FourCC = FourCC::new(*b"heix");
const BRAND_HEVC: FourCC = FourCC::new(*b"hevc");
const BRAND_HEVX: FourCC = FourCC::new(*b"hevx");
const BRAND_MIF1: FourCC = FourCC::new(*b"mif1");
const BRAND_MSF1: FourCC = FourCC::new(*b"msf1");
const HANDLER_PICT: FourCC = FourCC::new(*b"pict");

/// Well-known `infe` item type for an ISO/IEC 23008-12 image grid.
pub const ITEM_TYPE_GRID: FourCC = FourCC::new(*b"grid");
/// Well-known `infe` item type for an HEVC-coded image item.
pub const ITEM_TYPE_HVC1: FourCC = FourCC::new(*b"hvc1");

/// Verified absolute byte range within the `.HEIC` file.
///
/// Every `ByteRange` stored in [`HeifItemTable::locations`] has already been
/// checked against `file_len` (and `idat` bounds when `IdatOffset` is used).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// Absolute zero-based byte offset from start of stream.
    pub offset: u64,
    /// Length of this extent in bytes.
    pub length: u64,
}

impl ByteRange {
    /// Returns the exclusive end byte offset (`offset + length`).
    ///
    /// # Returns
    /// Saturating sum `self.offset + self.length`.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.offset.saturating_add(self.length)
    }
}

/// Metadata for a single item declared in `iinf` -> `infe`.
///
/// Each image, tile, thumbnail, or EXIF block in a `.HEIC` file is assigned an
/// entry here mapping its numeric `item_id` to a [`FourCC`] type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemInfo {
    /// Unique numeric item identifier referenced by `pitm`, `iloc`, `iref`, and `ipma`.
    pub item_id: u32,
    /// 4-byte item type (`grid`, `hvc1`, `Exif`, `mime`, etc.).
    pub item_type: FourCC,
    /// `true` when bit 0 of the `infe` flags is set (hidden helper item, e.g., individual tiles).
    pub hidden: bool,
    /// Optional null-terminated item name (empty if omitted).
    pub name: String,
}

/// How an item's byte extents in `iloc` are addressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstructionMethod {
    /// `construction_method == 0`: offsets are absolute file offsets (typically into `mdat`).
    FileOffset,
    /// `construction_method == 1`: offsets are relative to the `idat` box payload inside `meta`
    /// (commonly used by iPhones to store the tiny 8–12 byte `grid` descriptor).
    IdatOffset,
}

/// Verified byte location(s) of an item parsed from `iloc`.
///
/// An item's payload may be split across multiple non-contiguous `extents`, which
/// [`HeifItemTable::read_item_bytes`] concatenates in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemLocation {
    /// Numeric item identifier.
    pub item_id: u32,
    /// Addressing mode declared in `iloc`.
    pub method: ConstructionMethod,
    /// One or more bounds-checked absolute byte ranges in the file.
    pub extents: Vec<ByteRange>,
}

impl ItemLocation {
    /// Returns the total byte length summed across all extents.
    ///
    /// # Returns
    /// `Some(total_bytes)` if the sum fits in `u64`, or `None` on arithmetic overflow.
    #[must_use]
    pub fn total_len(&self) -> Option<u64> {
        self.extents
            .iter()
            .try_fold(0u64, |acc, ext| acc.checked_add(ext.length))
    }
}

/// A single directed reference box inside `iref` (e.g., `dimg`, `thmb`, `cdsc`).
///
/// Direction matters in ISO/IEC 23008-12:
/// - `dimg` (derived image): `from_item_id` is the `grid`, `to_item_ids` are its tiles.
/// - `thmb` (thumbnail): `from_item_id` is the thumbnail, `to_item_ids` contains the primary image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemReference {
    /// Reference type (`dimg`, `thmb`, `cdsc`, `auxl`, etc.).
    pub ref_type: FourCC,
    /// Source item ID of the reference.
    pub from_item_id: u32,
    /// Target item IDs in declared order.
    pub to_item_ids: Vec<u32>,
}

/// Decoded ISO/IEC 23008-12 `ImageGrid` descriptor plus ordered tile item IDs.
///
/// iPhones encode 12MP/48MP photos as a grid of independent 512x512 HEVC tiles
/// (e.g., 8x6 = 48 tiles) so tiles can be decoded in parallel and cropped to the
/// exact camera sensor dimensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageGrid {
    /// Number of tile rows (`rows_minus_one + 1`).
    pub rows: u32,
    /// Number of tile columns (`columns_minus_one + 1`).
    pub columns: u32,
    /// Reconstructed grid output width in pixels before `ispe`/`irot` adjustments.
    pub output_width: u32,
    /// Reconstructed grid output height in pixels before `ispe`/`irot` adjustments.
    pub output_height: u32,
    /// Ordered tile item IDs (`rows * columns` entries, row-major top-left to bottom-right).
    pub tile_item_ids: Vec<u32>,
}

/// Parsed item directory, verified locations, references, and primary grid layout.
///
/// Produced by [`parse_item_table`] or [`parse_item_table_from_tree`] and embedded
/// inside [`crate::ParsedHeic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeifItemTable {
    /// Total length of the input stream in bytes.
    pub file_len: u64,
    /// Major brand declared in `ftyp` (e.g., `heic`, `mif1`).
    pub major_brand: FourCC,
    /// Compatible brands declared in `ftyp`.
    pub compatible_brands: Vec<FourCC>,
    /// Primary image item ID declared in `pitm`.
    pub primary_item_id: u32,
    /// Map of `item_id -> ItemInfo` from `iinf` / `infe`.
    pub items: HashMap<u32, ItemInfo>,
    /// Map of `item_id -> ItemLocation` from `iloc` (every extent verified within `file_len`).
    pub locations: HashMap<u32, ItemLocation>,
    /// All directed item references from `iref`.
    pub references: Vec<ItemReference>,
    /// Parsed grid descriptor if the primary item has type `grid`, or `None` for single-image HEIC.
    pub primary_grid: Option<ImageGrid>,
    /// Embedded thumbnail item ID if a `thmb` reference points to `primary_item_id`.
    pub thumbnail_item_id: Option<u32>,
}

impl HeifItemTable {
    /// Reads all verified extents of `item_id` into a contiguous byte buffer,
    /// enforcing a `max_bytes` allocation cap.
    ///
    /// Seeks to each extent's absolute file offset and concatenates the bytes in
    /// order so callers receive a single `Vec<u8>` regardless of fragmentation.
    ///
    /// # Arguments
    /// * `reader` - Seekable stream backing this `.HEIC` file.
    /// * `item_id` - Numeric item ID to read from `locations`.
    /// * `max_bytes` - Maximum allowed total payload size in bytes (prevents OOM on hostile files).
    ///
    /// # Returns
    /// Contiguous `Vec<u8>` containing all extent bytes of `item_id`.
    ///
    /// # Errors
    /// * [`HeifError::InvalidBox`] if `item_id` has no `iloc` entry, lengths overflow,
    ///   or total payload exceeds `max_bytes`.
    /// * [`HeifError::UnexpectedEof`] / [`HeifError::Io`] if seeking or reading an extent fails.
    pub fn read_item_bytes<R: Read + Seek>(
        &self,
        reader: &mut R,
        item_id: u32,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let loc = self.locations.get(&item_id).ok_or(HeifError::InvalidBox {
            offset: 0,
            reason: "requested item has no iloc location entry",
        })?;

        let total_u64 = loc.total_len().ok_or(HeifError::InvalidBox {
            offset: 0,
            reason: "item extent lengths overflow u64",
        })?;
        let total = usize::try_from(total_u64).map_err(|_| HeifError::InvalidBox {
            offset: 0,
            reason: "item byte length exceeds addressable memory",
        })?;
        if total > max_bytes {
            return Err(HeifError::InvalidBox {
                offset: 0,
                reason: "item payload exceeds maximum allowed size",
            });
        }

        let mut out = Vec::with_capacity(total);
        for extent in &loc.extents {
            let ext_len = usize::try_from(extent.length).map_err(|_| HeifError::InvalidBox {
                offset: extent.offset,
                reason: "extent length exceeds addressable memory",
            })?;
            reader.seek(SeekFrom::Start(extent.offset))?;
            let start_len = out.len();
            out.resize(start_len.saturating_add(ext_len), 0);
            let dst = out.get_mut(start_len..).ok_or(HeifError::InvalidBox {
                offset: extent.offset,
                reason: "internal extent buffer slice out of bounds",
            })?;
            reader.read_exact(dst).map_err(|err| {
                if err.kind() == std::io::ErrorKind::UnexpectedEof {
                    HeifError::UnexpectedEof {
                        offset: extent.offset,
                    }
                } else {
                    HeifError::Io(err)
                }
            })?;
        }

        Ok(out)
    }
}

/// Bounds-checked big-endian cursor over an in-memory byte slice.
///
/// Similar to Java's `ByteBuffer` (in big-endian network byte order), except it
/// borrows `&'a [u8]` with zero copying, tracks the original file `base_offset`
/// for accurate error reporting, and never panics on truncated buffers.
pub(crate) struct ByteReader<'a> {
    data: &'a [u8],
    pos: usize,
    base_offset: u64,
}

impl<'a> ByteReader<'a> {
    /// Creates a new cursor starting at byte 0 of `data`.
    ///
    /// # Arguments
    /// * `data` - Borrowed box payload bytes to parse.
    /// * `base_offset` - Absolute file offset where `data[0]` originated (for error diagnostics).
    pub(crate) fn new(data: &'a [u8], base_offset: u64) -> Self {
        Self {
            data,
            pos: 0,
            base_offset,
        }
    }

    /// Returns the number of unread bytes remaining in the slice.
    pub(crate) fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    /// Returns the current absolute file byte offset (`base_offset + pos`).
    pub(crate) fn current_offset(&self) -> u64 {
        self.base_offset
            .saturating_add(u64::try_from(self.pos).unwrap_or(u64::MAX))
    }

    /// Advances the cursor by `len` bytes and returns a borrowed sub-slice.
    ///
    /// # Errors
    /// Returns [`HeifError::UnexpectedEof`] if fewer than `len` bytes remain.
    pub(crate) fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(HeifError::UnexpectedEof {
                offset: self.current_offset(),
            })?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or(HeifError::UnexpectedEof {
                offset: self.current_offset(),
            })?;
        self.pos = end;
        Ok(slice)
    }

    /// Reads one unsigned 8-bit integer and advances by 1 byte.
    pub(crate) fn read_u8(&mut self) -> Result<u8> {
        let b = self.read_bytes(1)?;
        b.first().copied().ok_or(HeifError::UnexpectedEof {
            offset: self.current_offset(),
        })
    }

    /// Reads a big-endian `u16` and advances by 2 bytes.
    pub(crate) fn read_u16_be(&mut self) -> Result<u16> {
        let b = self.read_bytes(2)?;
        let arr: [u8; 2] = b.try_into().map_err(|_| HeifError::UnexpectedEof {
            offset: self.current_offset(),
        })?;
        Ok(u16::from_be_bytes(arr))
    }

    /// Reads a big-endian `u32` and advances by 4 bytes.
    pub(crate) fn read_u32_be(&mut self) -> Result<u32> {
        let b = self.read_bytes(4)?;
        let arr: [u8; 4] = b.try_into().map_err(|_| HeifError::UnexpectedEof {
            offset: self.current_offset(),
        })?;
        Ok(u32::from_be_bytes(arr))
    }

    /// Reads a big-endian `u64` and advances by 8 bytes.
    pub(crate) fn read_u64_be(&mut self) -> Result<u64> {
        let b = self.read_bytes(8)?;
        let arr: [u8; 8] = b.try_into().map_err(|_| HeifError::UnexpectedEof {
            offset: self.current_offset(),
        })?;
        Ok(u64::from_be_bytes(arr))
    }

    /// Reads 4 bytes as a [`FourCC`] identifier and advances by 4 bytes.
    pub(crate) fn read_fourcc(&mut self) -> Result<FourCC> {
        let b = self.read_bytes(4)?;
        let arr: [u8; 4] = b.try_into().map_err(|_| HeifError::UnexpectedEof {
            offset: self.current_offset(),
        })?;
        Ok(FourCC::new(arr))
    }

    /// Reads an ISO-BMFF variable-width big-endian unsigned integer (`0`, `4`, or `8` bytes).
    ///
    /// Used when parsing `iloc`, where each offset/length width is encoded in a 4-bit nibble.
    ///
    /// # Arguments
    /// * `byte_width` - Number of bytes to consume: `0` (returns `0`), `4` (`u32`), or `8` (`u64`).
    ///
    /// # Errors
    /// * [`HeifError::InvalidBox`] if `byte_width` is not `0`, `4`, or `8`.
    /// * [`HeifError::UnexpectedEof`] if fewer than `byte_width` bytes remain.
    pub(crate) fn read_var_uint(&mut self, byte_width: u8) -> Result<u64> {
        match byte_width {
            0 => Ok(0),
            4 => Ok(u64::from(self.read_u32_be()?)),
            8 => self.read_u64_be(),
            _ => Err(HeifError::InvalidBox {
                offset: self.current_offset(),
                reason: "iloc field width nibble must be 0, 4, or 8",
            }),
        }
    }

    /// Reads a null-terminated UTF-8 string if bytes remain; returns an empty string at EOF.
    ///
    /// Invalid UTF-8 sequences are replaced lossily (`U+FFFD`) rather than failing the parse.
    pub(crate) fn read_cstr_optional(&mut self) -> String {
        let Some(rest) = self.data.get(self.pos..) else {
            return String::new();
        };
        if rest.is_empty() {
            return String::new();
        }
        match rest.iter().position(|&b| b == 0) {
            Some(nul_idx) => {
                let text = rest
                    .get(..nul_idx)
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .unwrap_or_default();
                self.pos = self.pos.saturating_add(nul_idx).saturating_add(1);
                text
            }
            None => {
                self.pos = self.data.len();
                String::from_utf8_lossy(rest).into_owned()
            }
        }
    }
}

/// Reads a single metadata box payload into memory with an explicit size cap.
///
/// # Arguments
/// * `reader` - Seekable input stream; will be seeked to `header.payload_offset()`.
/// * `header` - Validated [`BoxHeader`] whose payload will be read.
/// * `max_bytes` - Safety allocation cap in bytes.
///
/// # Returns
/// Exact payload bytes (`Vec<u8>`) of length `header.payload_size()`.
///
/// # Errors
/// * [`HeifError::InvalidBox`] if the payload exceeds `max_bytes` or `usize::MAX`.
/// * [`HeifError::UnexpectedEof`] / [`HeifError::Io`] on stream read errors.
pub(crate) fn read_box_payload<R: Read + Seek>(
    reader: &mut R,
    header: &BoxHeader,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let payload_size = usize::try_from(header.payload_size()).map_err(|_| HeifError::InvalidBox {
        offset: header.offset,
        reason: "box payload exceeds addressable memory",
    })?;
    if payload_size > max_bytes {
        return Err(HeifError::InvalidBox {
            offset: header.offset,
            reason: "metadata box payload exceeds safety limit",
        });
    }

    reader.seek(SeekFrom::Start(header.payload_offset()))?;
    let mut buf = vec![0u8; payload_size];
    reader.read_exact(&mut buf).map_err(|err| {
        if err.kind() == std::io::ErrorKind::UnexpectedEof {
            HeifError::UnexpectedEof {
                offset: header.payload_offset(),
            }
        } else {
            HeifError::Io(err)
        }
    })?;
    Ok(buf)
}

/// Parses the HEIF item table, locations, references, and primary `grid` from a stream.
///
/// Convenience entry point that walks the box tree and immediately delegates to
/// [`parse_item_table_from_tree`]. Call [`crate::parse_heic`] instead if you also
/// need image properties (`ispe`, `irot`, `hvcC`).
///
/// # Arguments
/// * `reader` - Seekable stream containing a `.HEIC` file.
///
/// # Returns
/// A validated [`HeifItemTable`] with all `iloc` extents bounds-checked against file length.
///
/// # Errors
/// Returns [`HeifError`] if required boxes (`ftyp`, `meta`, `pitm`, `iinf`, `iloc`) are
/// missing/malformed, the brand is not HEIF/HEIC, or any extent points past EOF.
pub fn parse_item_table<R: Read + Seek>(reader: &mut R) -> Result<HeifItemTable> {
    let file_len = stream_len(reader)?;
    let tree = parse_box_tree(reader)?;
    parse_item_table_from_tree(reader, &tree, file_len)
}

/// Parses the HEIF item table using a previously walked box tree.
///
/// Avoids walking the box tree twice when [`crate::parse_heic`] parses both items
/// and `iprp` properties from the same stream.
///
/// # Arguments
/// * `reader` - Seekable stream backing `tree`.
/// * `tree` - Top-level box tree produced by [`crate::parse_box_tree`].
/// * `file_len` - Total byte length of `reader` used to validate `iloc` extents.
///
/// # Returns
/// Populated [`HeifItemTable`] including resolved `primary_grid` (if the primary item
/// is a `grid`) and `thumbnail_item_id` (if a `thmb` reference points to the primary item).
///
/// # Errors
/// * [`HeifError::InvalidBox`] if required boxes are missing or cross-references fail validation.
/// * [`HeifError::UnsupportedFormat`] if `ftyp` is not HEIF/HEIC, `hdlr` is not `pict`,
///   or an unsupported box version / `iloc` construction method is encountered.
/// * [`HeifError::UnexpectedEof`] / [`HeifError::Io`] on truncated or unreadable payloads.
pub fn parse_item_table_from_tree<R: Read + Seek>(
    reader: &mut R,
    tree: &[BoxNode],
    file_len: u64,
) -> Result<HeifItemTable> {
    let ftyp_node = find_child(tree, FourCC::FTYP).ok_or(HeifError::InvalidBox {
        offset: 0,
        reason: "missing required ftyp box",
    })?;
    let (major_brand, compatible_brands) = parse_ftyp(reader, &ftyp_node.header)?;

    let meta_node = find_child(tree, FourCC::META).ok_or(HeifError::InvalidBox {
        offset: 0,
        reason: "missing required meta box",
    })?;

    if let Some(hdlr_node) = find_child(&meta_node.children, FourCC::HDLR) {
        validate_hdlr(reader, &hdlr_node.header)?;
    }

    let pitm_node = find_child(&meta_node.children, FourCC::PITM).ok_or(HeifError::InvalidBox {
        offset: meta_node.header.offset,
        reason: "missing required pitm box in meta",
    })?;
    let primary_item_id = parse_pitm(reader, &pitm_node.header)?;

    let iinf_node = find_child(&meta_node.children, FourCC::IINF).ok_or(HeifError::InvalidBox {
        offset: meta_node.header.offset,
        reason: "missing required iinf box in meta",
    })?;
    let items = parse_iinf(reader, iinf_node)?;

    let iloc_node = find_child(&meta_node.children, FourCC::ILOC).ok_or(HeifError::InvalidBox {
        offset: meta_node.header.offset,
        reason: "missing required iloc box in meta",
    })?;
    let idat_header = find_child(&meta_node.children, FourCC::IDAT).map(|n| n.header);
    let locations = parse_iloc(reader, &iloc_node.header, idat_header.as_ref(), file_len)?;

    let references = match find_child(&meta_node.children, FourCC::IREF) {
        Some(iref_node) => parse_iref(reader, iref_node)?,
        None => Vec::new(),
    };

    let primary_type = items
        .get(&primary_item_id)
        .ok_or(HeifError::InvalidBox {
            offset: pitm_node.header.offset,
            reason: "pitm primary_item_id does not exist in iinf",
        })?
        .item_type;

    // Find embedded thumbnail: in ISO/IEC 23008-12, `thmb` points FROM thumbnail TO master image.
    let thumbnail_item_id = references
        .iter()
        .find(|r| r.ref_type == FourCC::THMB && r.to_item_ids.contains(&primary_item_id))
        .map(|r| r.from_item_id);

    let mut table = HeifItemTable {
        file_len,
        major_brand,
        compatible_brands,
        primary_item_id,
        items,
        locations,
        references,
        primary_grid: None,
        thumbnail_item_id,
    };

    if primary_type == ITEM_TYPE_GRID {
        let grid = parse_primary_grid(reader, &table, primary_item_id)?;
        table.primary_grid = Some(grid);
    }

    Ok(table)
}

/// Finds the first direct child box in `nodes` matching `box_type`.
fn find_child(nodes: &[BoxNode], box_type: FourCC) -> Option<&BoxNode> {
    nodes.iter().find(|n| n.header.box_type == box_type)
}

/// Returns `true` if `brand` is one of the recognized HEIF/HEIC `ftyp` brands.
fn is_heif_brand(brand: FourCC) -> bool {
    matches!(
        brand,
        BRAND_HEIC | BRAND_HEIX | BRAND_HEVC | BRAND_HEVX | BRAND_MIF1 | BRAND_MSF1
    )
}

/// Parses the `ftyp` box and verifies that either the major brand or a compatible
/// brand identifies a HEIF/HEIC container.
///
/// # Returns
/// `(major_brand, compatible_brands)`.
///
/// # Errors
/// Returns [`HeifError::UnsupportedFormat`] if no HEIF/HEIC brand is present.
fn parse_ftyp<R: Read + Seek>(
    reader: &mut R,
    header: &BoxHeader,
) -> Result<(FourCC, Vec<FourCC>)> {
    let payload = read_box_payload(reader, header, MAX_META_BOX_BYTES)?;
    let mut cur = ByteReader::new(&payload, header.payload_offset());
    let major_brand = cur.read_fourcc()?;
    let _minor_version = cur.read_u32_be()?;

    let mut compatible = Vec::new();
    while cur.remaining() >= 4 {
        compatible.push(cur.read_fourcc()?);
    }

    if !is_heif_brand(major_brand) && !compatible.iter().copied().any(is_heif_brand) {
        return Err(HeifError::UnsupportedFormat(
            "ftyp does not declare a recognized HEIF/HEIC brand",
        ));
    }

    Ok((major_brand, compatible))
}

/// Validates that the `meta` container's `hdlr` box declares the `pict` (still picture) handler.
///
/// # Errors
/// Returns [`HeifError::UnsupportedFormat`] if `handler_type != FourCC(*b"pict")`.
fn validate_hdlr<R: Read + Seek>(reader: &mut R, header: &BoxHeader) -> Result<()> {
    let payload = read_box_payload(reader, header, MAX_META_BOX_BYTES)?;
    let mut cur = ByteReader::new(&payload, header.payload_offset());
    let _version_and_flags = cur.read_bytes(4)?;
    let _pre_defined = cur.read_u32_be()?;
    let handler_type = cur.read_fourcc()?;
    if handler_type != HANDLER_PICT {
        return Err(HeifError::UnsupportedFormat(
            "meta hdlr handler_type is not 'pict'",
        ));
    }
    Ok(())
}

/// Parses the `pitm` (Primary Item) FullBox (v0 `u16` or v1 `u32`).
///
/// # Returns
/// The numeric `item_id` of the primary image item.
///
/// # Errors
/// Returns [`HeifError::UnsupportedFormat`] if `pitm` version is greater than 1.
fn parse_pitm<R: Read + Seek>(reader: &mut R, header: &BoxHeader) -> Result<u32> {
    let fb = read_full_box_header(reader, header)?;
    let payload = read_box_payload(reader, header, MAX_META_BOX_BYTES)?;
    let mut cur = ByteReader::new(&payload, header.payload_offset());
    let _ = cur.read_bytes(4)?; // skip FullBox header already read

    match fb.version {
        0 => Ok(u32::from(cur.read_u16_be()?)),
        1 => cur.read_u32_be(),
        _ => Err(HeifError::UnsupportedFormat(
            "unsupported pitm box version (expected 0 or 1)",
        )),
    }
}

/// Parses every `infe` child inside `iinf` into an `item_id -> ItemInfo` map.
///
/// # Errors
/// Returns [`HeifError::InvalidBox`] if child count exceeds `MAX_ITEM_COUNT`.
fn parse_iinf<R: Read + Seek>(
    reader: &mut R,
    iinf_node: &BoxNode,
) -> Result<HashMap<u32, ItemInfo>> {
    if iinf_node.children.len() > MAX_ITEM_COUNT {
        return Err(HeifError::InvalidBox {
            offset: iinf_node.header.offset,
            reason: "iinf item count exceeds safety limit",
        });
    }

    let mut items = HashMap::with_capacity(iinf_node.children.len());
    for child in &iinf_node.children {
        if child.header.box_type != FourCC::INFE {
            continue;
        }
        let info = parse_infe(reader, &child.header)?;
        items.insert(info.item_id, info);
    }
    Ok(items)
}

/// Parses a single `infe` (Item Info Entry) FullBox (v2 `u16` ID or v3 `u32` ID).
///
/// Bit 0 of the `FullBox` flags indicates whether the item is hidden (typical for
/// individual grid tiles and thumbnails that should not be displayed standalone).
///
/// # Errors
/// Returns [`HeifError::UnsupportedFormat`] for `infe` versions other than 2 or 3.
fn parse_infe<R: Read + Seek>(reader: &mut R, header: &BoxHeader) -> Result<ItemInfo> {
    let fb: FullBoxHeader = read_full_box_header(reader, header)?;
    let payload = read_box_payload(reader, header, MAX_META_BOX_BYTES)?;
    let mut cur = ByteReader::new(&payload, header.payload_offset());
    let _ = cur.read_bytes(4)?; // FullBox header

    let item_id = match fb.version {
        2 => u32::from(cur.read_u16_be()?),
        3 => cur.read_u32_be()?,
        _ => {
            return Err(HeifError::UnsupportedFormat(
                "unsupported infe box version (expected 2 or 3)",
            ));
        }
    };

    let _protection_index = cur.read_u16_be()?;
    let item_type = cur.read_fourcc()?;
    let name = cur.read_cstr_optional();
    let hidden = (fb.flags_u32() & 1) != 0;

    Ok(ItemInfo {
        item_id,
        item_type,
        hidden,
        name,
    })
}

/// Parses all directed reference sub-boxes (`dimg`, `thmb`, `cdsc`, etc.) inside `iref`.
///
/// Uses 16-bit item IDs when `iref` is version 0 and 32-bit item IDs for version 1.
///
/// # Errors
/// Returns [`HeifError::InvalidBox`] if `iref` lacks a `FullBoxHeader` or
/// [`HeifError::UnsupportedFormat`] if version > 1.
fn parse_iref<R: Read + Seek>(
    reader: &mut R,
    iref_node: &BoxNode,
) -> Result<Vec<ItemReference>> {
    let fb = iref_node.full_box.ok_or(HeifError::InvalidBox {
        offset: iref_node.header.offset,
        reason: "iref missing FullBox header",
    })?;
    if fb.version > 1 {
        return Err(HeifError::UnsupportedFormat(
            "unsupported iref box version (expected 0 or 1)",
        ));
    }

    let mut refs = Vec::with_capacity(iref_node.children.len());
    for child in &iref_node.children {
        let payload = read_box_payload(reader, &child.header, MAX_META_BOX_BYTES)?;
        let mut cur = ByteReader::new(&payload, child.header.payload_offset());

        let from_item_id = if fb.version == 0 {
            u32::from(cur.read_u16_be()?)
        } else {
            cur.read_u32_be()?
        };

        let ref_count = usize::from(cur.read_u16_be()?);
        let mut to_item_ids = Vec::with_capacity(ref_count);
        for _ in 0..ref_count {
            let target = if fb.version == 0 {
                u32::from(cur.read_u16_be()?)
            } else {
                cur.read_u32_be()?
            };
            to_item_ids.push(target);
        }

        refs.push(ItemReference {
            ref_type: child.header.box_type,
            from_item_id,
            to_item_ids,
        });
    }

    Ok(refs)
}

/// Validates an ISO/IEC 14496-12 `iloc` 4-bit field-width nibble (must be `0`, `4`, or `8`).
fn validate_nibble_width(nibble: u8, offset: u64) -> Result<u8> {
    match nibble {
        0 | 4 | 8 => Ok(nibble),
        _ => Err(HeifError::InvalidBox {
            offset,
            reason: "iloc nibble width must be 0, 4, or 8",
        }),
    }
}

/// Parses the `iloc` (Item Location) box (versions 0, 1, and 2) and verifies every
/// extent against `file_len` (and `idat_header` for `construction_method == 1`).
///
/// # Arguments
/// * `reader` - Seekable input stream.
/// * `header` - Validated `iloc` [`BoxHeader`].
/// * `idat_header` - Optional `idat` box header inside `meta`, required if any item uses `IdatOffset`.
/// * `file_len` - Total file length in bytes for bounds checking.
///
/// # Returns
/// Map of `item_id -> ItemLocation` containing only bounds-verified absolute byte ranges.
///
/// # Errors
/// Returns [`HeifError::UnsupportedFormat`] for unsupported versions, external data references,
/// `length_size == 0`, or `construction_method == 2`; [`HeifError::InvalidBox`] or
/// [`HeifError::UnexpectedEof`] for malformed or out-of-bounds extents.
fn parse_iloc<R: Read + Seek>(
    reader: &mut R,
    header: &BoxHeader,
    idat_header: Option<&BoxHeader>,
    file_len: u64,
) -> Result<HashMap<u32, ItemLocation>> {
    let fb = read_full_box_header(reader, header)?;
    if fb.version > 2 {
        return Err(HeifError::UnsupportedFormat(
            "unsupported iloc box version (expected 0, 1, or 2)",
        ));
    }

    let payload = read_box_payload(reader, header, MAX_META_BOX_BYTES)?;
    let mut cur = ByteReader::new(&payload, header.payload_offset());
    let _ = cur.read_bytes(4)?; // FullBox header

    let sizes_byte0 = cur.read_u8()?;
    let sizes_byte1 = cur.read_u8()?;

    let offset_size = validate_nibble_width((sizes_byte0 >> 4) & 0x0F, cur.current_offset())?;
    let length_size = validate_nibble_width(sizes_byte0 & 0x0F, cur.current_offset())?;
    let base_offset_size = validate_nibble_width((sizes_byte1 >> 4) & 0x0F, cur.current_offset())?;
    let index_size = if fb.version == 1 || fb.version == 2 {
        validate_nibble_width(sizes_byte1 & 0x0F, cur.current_offset())?
    } else {
        0
    };

    if length_size == 0 {
        return Err(HeifError::UnsupportedFormat(
            "iloc length_size=0 (implicit extent length) is not supported",
        ));
    }

    let item_count_u32 = if fb.version < 2 {
        u32::from(cur.read_u16_be()?)
    } else {
        cur.read_u32_be()?
    };
    let item_count = usize::try_from(item_count_u32).map_err(|_| HeifError::InvalidBox {
        offset: cur.current_offset(),
        reason: "iloc item_count exceeds addressable memory",
    })?;
    if item_count > MAX_ITEM_COUNT {
        return Err(HeifError::InvalidBox {
            offset: cur.current_offset(),
            reason: "iloc item_count exceeds safety limit",
        });
    }

    let mut locations = HashMap::with_capacity(item_count);
    for _ in 0..item_count {
        let item_id = if fb.version < 2 {
            u32::from(cur.read_u16_be()?)
        } else {
            cur.read_u32_be()?
        };

        let construction_method_raw = if fb.version == 1 || fb.version == 2 {
            cur.read_u16_be()? & 0x000F
        } else {
            0
        };

        let method = match construction_method_raw {
            0 => ConstructionMethod::FileOffset,
            1 => ConstructionMethod::IdatOffset,
            2 => {
                return Err(HeifError::UnsupportedFormat(
                    "iloc construction_method=2 (item offset) is not supported",
                ));
            }
            _ => {
                return Err(HeifError::InvalidBox {
                    offset: cur.current_offset(),
                    reason: "invalid iloc construction_method",
                });
            }
        };

        let data_reference_index = cur.read_u16_be()?;
        if data_reference_index != 0 {
            return Err(HeifError::UnsupportedFormat(
                "external iloc data_reference_index is not supported",
            ));
        }

        let base_offset = cur.read_var_uint(base_offset_size)?;
        let extent_count = usize::from(cur.read_u16_be()?);
        let mut extents = Vec::with_capacity(extent_count);

        for _ in 0..extent_count {
            if (fb.version == 1 || fb.version == 2) && index_size > 0 {
                let _extent_index = cur.read_var_uint(index_size)?;
            }
            let extent_offset = cur.read_var_uint(offset_size)?;
            let extent_length = cur.read_var_uint(length_size)?;

            let range = resolve_and_verify_extent(
                method,
                base_offset,
                extent_offset,
                extent_length,
                idat_header,
                file_len,
                cur.current_offset(),
            )?;
            extents.push(range);
        }

        locations.insert(
            item_id,
            ItemLocation {
                item_id,
                method,
                extents,
            },
        );
    }

    Ok(locations)
}

/// Resolves a single `iloc` extent into a verified absolute file [`ByteRange`].
///
/// Adds `base_offset + extent_offset` (plus `idat.payload_offset()` when
/// `method == IdatOffset`) using overflow-checked arithmetic, and guarantees the
/// resulting range lies strictly inside `idat` (if applicable) and `file_len`.
///
/// # Arguments
/// * `method` - Addressing mode (`FileOffset` or `IdatOffset`).
/// * `base_offset` - Per-item base offset from `iloc`.
/// * `extent_offset` - Per-extent offset added to `base_offset`.
/// * `extent_length` - Extent byte length.
/// * `idat_header` - Optional `idat` box header inside `meta`.
/// * `file_len` - Total input stream length in bytes.
/// * `error_offset` - File offset inside `iloc` attached to any returned error.
///
/// # Returns
/// Verified absolute [`ByteRange`] safe to seek and read later.
///
/// # Errors
/// * [`HeifError::InvalidBox`] on integer overflow, missing `idat`, or `idat` overrun.
/// * [`HeifError::UnexpectedEof`] if the resolved extent ends past `file_len`.
fn resolve_and_verify_extent(
    method: ConstructionMethod,
    base_offset: u64,
    extent_offset: u64,
    extent_length: u64,
    idat_header: Option<&BoxHeader>,
    file_len: u64,
    error_offset: u64,
) -> Result<ByteRange> {
    let rel_offset = base_offset
        .checked_add(extent_offset)
        .ok_or(HeifError::InvalidBox {
            offset: error_offset,
            reason: "iloc extent offset overflow",
        })?;

    let abs_offset = match method {
        ConstructionMethod::FileOffset => rel_offset,
        ConstructionMethod::IdatOffset => {
            let idat = idat_header.ok_or(HeifError::InvalidBox {
                offset: error_offset,
                reason: "iloc uses construction_method=1 (idat) but meta has no idat box",
            })?;
            let rel_end = rel_offset
                .checked_add(extent_length)
                .ok_or(HeifError::InvalidBox {
                    offset: error_offset,
                    reason: "iloc idat extent end overflow",
                })?;
            if rel_end > idat.payload_size() {
                return Err(HeifError::InvalidBox {
                    offset: error_offset,
                    reason: "iloc idat extent exceeds idat payload bounds",
                });
            }
            idat.payload_offset()
                .checked_add(rel_offset)
                .ok_or(HeifError::InvalidBox {
                    offset: error_offset,
                    reason: "iloc idat absolute offset overflow",
                })?
        }
    };

    let abs_end = abs_offset
        .checked_add(extent_length)
        .ok_or(HeifError::InvalidBox {
            offset: error_offset,
            reason: "iloc extent end overflow",
        })?;

    if abs_end > file_len {
        return Err(HeifError::UnexpectedEof { offset: file_len });
    }

    Ok(ByteRange {
        offset: abs_offset,
        length: extent_length,
    })
}

/// Parses the ISO/IEC 23008-12 `ImageGrid` descriptor for a `grid` primary item
/// and cross-checks its `dimg` tile references against `iinf` and `iloc`.
///
/// # Arguments
/// * `reader` - Seekable input stream used to read the `grid` item's payload (often in `idat`).
/// * `table` - Partially constructed [`HeifItemTable`] containing `items`, `locations`, and `references`.
/// * `primary_item_id` - Item ID of the primary `grid` item.
///
/// # Returns
/// Validated [`ImageGrid`] whose `tile_item_ids.len() == rows * columns` and where
/// every tile ID is guaranteed to exist in both `table.items` and `table.locations`.
///
/// # Errors
/// * [`HeifError::UnsupportedFormat`] if the grid descriptor version is not 0.
/// * [`HeifError::InvalidBox`] if output dimensions are zero, `dimg` is missing,
///   tile count mismatches `rows * columns`, or any tile lacks `iinf`/`iloc` entries.
fn parse_primary_grid<R: Read + Seek>(
    reader: &mut R,
    table: &HeifItemTable,
    primary_item_id: u32,
) -> Result<ImageGrid> {
    let payload = table.read_item_bytes(reader, primary_item_id, MAX_GRID_PAYLOAD_BYTES)?;
    let loc_offset = table
        .locations
        .get(&primary_item_id)
        .and_then(|l| l.extents.first())
        .map_or(0, |e| e.offset);

    let mut cur = ByteReader::new(&payload, loc_offset);
    let version = cur.read_u8()?;
    if version != 0 {
        return Err(HeifError::UnsupportedFormat(
            "unsupported ImageGrid version (expected 0)",
        ));
    }

    let flags = cur.read_u8()?;
    let rows = u32::from(cur.read_u8()?).saturating_add(1);
    let columns = u32::from(cur.read_u8()?).saturating_add(1);

    let (output_width, output_height) = if (flags & 1) == 0 {
        (u32::from(cur.read_u16_be()?), u32::from(cur.read_u16_be()?))
    } else {
        (cur.read_u32_be()?, cur.read_u32_be()?)
    };

    if output_width == 0 || output_height == 0 {
        return Err(HeifError::InvalidBox {
            offset: loc_offset,
            reason: "ImageGrid output dimensions must be non-zero",
        });
    }

    let dimg = table
        .references
        .iter()
        .find(|r| r.ref_type == FourCC::DIMG && r.from_item_id == primary_item_id)
        .ok_or(HeifError::InvalidBox {
            offset: loc_offset,
            reason: "primary grid item is missing dimg tile references in iref",
        })?;

    let expected_tiles = usize::try_from(rows.checked_mul(columns).ok_or(HeifError::InvalidBox {
        offset: loc_offset,
        reason: "grid tile count overflow",
    })?)
    .map_err(|_| HeifError::InvalidBox {
        offset: loc_offset,
        reason: "grid tile count exceeds addressable memory",
    })?;

    if dimg.to_item_ids.len() != expected_tiles {
        return Err(HeifError::InvalidBox {
            offset: loc_offset,
            reason: "dimg tile reference count does not match rows * columns",
        });
    }

    for &tile_id in &dimg.to_item_ids {
        if !table.items.contains_key(&tile_id) || !table.locations.contains_key(&tile_id) {
            return Err(HeifError::InvalidBox {
                offset: loc_offset,
                reason: "grid dimg references a tile item missing from iinf or iloc",
            });
        }
    }

    Ok(ImageGrid {
        rows,
        columns,
        output_width,
        output_height,
        tile_item_ids: dimg.to_item_ids.clone(),
    })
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

    fn build_synthetic_grid_heic(tamper_iloc_oob: bool) -> Vec<u8> {
        let ftyp = make_box(b"ftyp", b"heic\x00\x00\x00\x00mif1heic");
        let hdlr = make_full_box(b"hdlr", 0, [0, 0, 0], b"\x00\x00\x00\x00pict\x00\x00\x00\x00");
        let pitm = make_full_box(b"pitm", 0, [0, 0, 0], &1u16.to_be_bytes());

        // 4 items: 1=grid, 2=hvc1 tile, 3=hvc1 tile, 4=hvc1 thumbnail
        let infe1 = make_full_box(b"infe", 2, [0, 0, 0], b"\x00\x01\x00\x00grid\x00");
        let infe2 = make_full_box(b"infe", 2, [0, 0, 1], b"\x00\x02\x00\x00hvc1\x00");
        let infe3 = make_full_box(b"infe", 2, [0, 0, 1], b"\x00\x03\x00\x00hvc1\x00");
        let infe4 = make_full_box(b"infe", 2, [0, 0, 1], b"\x00\x04\x00\x00hvc1\x00");
        let mut iinf_body = Vec::new();
        iinf_body.extend_from_slice(&4u16.to_be_bytes());
        iinf_body.extend_from_slice(&infe1);
        iinf_body.extend_from_slice(&infe2);
        iinf_body.extend_from_slice(&infe3);
        iinf_body.extend_from_slice(&infe4);
        let iinf = make_full_box(b"iinf", 0, [0, 0, 0], &iinf_body);

        // iref: dimg (1 -> [2, 3]), thmb (4 -> [1])
        let mut dimg_body = Vec::new();
        dimg_body.extend_from_slice(&1u16.to_be_bytes());
        dimg_body.extend_from_slice(&2u16.to_be_bytes());
        dimg_body.extend_from_slice(&2u16.to_be_bytes());
        dimg_body.extend_from_slice(&3u16.to_be_bytes());
        let dimg = make_box(b"dimg", &dimg_body);

        let mut thmb_body = Vec::new();
        thmb_body.extend_from_slice(&4u16.to_be_bytes());
        thmb_body.extend_from_slice(&1u16.to_be_bytes());
        thmb_body.extend_from_slice(&1u16.to_be_bytes());
        let thmb = make_box(b"thmb", &thmb_body);

        let mut iref_body = Vec::new();
        iref_body.extend_from_slice(&dimg);
        iref_body.extend_from_slice(&thmb);
        let iref = make_full_box(b"iref", 0, [0, 0, 0], &iref_body);

        // idat holds 8-byte grid descriptor: 1 row x 2 cols, 1000x500
        let grid_payload: [u8; 8] = [
            0, // version
            0, // flags (16-bit dimensions)
            0, // rows_minus_one -> 1 row
            1, // cols_minus_one -> 2 cols
            0x03, 0xE8, // output_width = 1000
            0x01, 0xF4, // output_height = 500
        ];
        let idat = make_box(b"idat", &grid_payload);

        // Build iloc v1 with offset_size=4, length_size=4, base_offset_size=0, index_size=0
        let build_iloc = |mdat_payload_offset: u32| -> Vec<u8> {
            let mut body = Vec::new();
            body.push(0x44); // offset_size=4, length_size=4
            body.push(0x00); // base_offset_size=0, index_size=0
            body.extend_from_slice(&4u16.to_be_bytes()); // item_count = 4

            // Item 1 (grid): construction_method=1 (idat), offset=0, length=8
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&1u16.to_be_bytes()); // construction_method = 1
            body.extend_from_slice(&0u16.to_be_bytes()); // data_ref_idx = 0
            body.extend_from_slice(&1u16.to_be_bytes()); // extent_count = 1
            body.extend_from_slice(&0u32.to_be_bytes());
            body.extend_from_slice(&8u32.to_be_bytes());

            // Item 2 (tile 0): file offset
            body.extend_from_slice(&2u16.to_be_bytes());
            body.extend_from_slice(&0u16.to_be_bytes());
            body.extend_from_slice(&0u16.to_be_bytes());
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&mdat_payload_offset.to_be_bytes());
            body.extend_from_slice(&4u32.to_be_bytes());

            // Item 3 (tile 1): file offset
            body.extend_from_slice(&3u16.to_be_bytes());
            body.extend_from_slice(&0u16.to_be_bytes());
            body.extend_from_slice(&0u16.to_be_bytes());
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&(mdat_payload_offset + 4).to_be_bytes());
            body.extend_from_slice(&4u32.to_be_bytes());

            // Item 4 (thumb): optionally out-of-bounds
            body.extend_from_slice(&4u16.to_be_bytes());
            body.extend_from_slice(&0u16.to_be_bytes());
            body.extend_from_slice(&0u16.to_be_bytes());
            body.extend_from_slice(&1u16.to_be_bytes());
            body.extend_from_slice(&(mdat_payload_offset + 8).to_be_bytes());
            let thumb_len = if tamper_iloc_oob { 9999u32 } else { 4u32 };
            body.extend_from_slice(&thumb_len.to_be_bytes());

            make_full_box(b"iloc", 1, [0, 0, 0], &body)
        };

        // First pass to know exact meta size -> mdat payload offset.
        let dummy_iloc = build_iloc(0);
        let meta_size = 12 + hdlr.len() + pitm.len() + iinf.len() + iref.len() + idat.len() + dummy_iloc.len();
        let mdat_payload_offset = u32::try_from(ftyp.len() + meta_size + 8).unwrap();
        let iloc = build_iloc(mdat_payload_offset);

        let mut meta_body = Vec::new();
        meta_body.extend_from_slice(&hdlr);
        meta_body.extend_from_slice(&pitm);
        meta_body.extend_from_slice(&iinf);
        meta_body.extend_from_slice(&iref);
        meta_body.extend_from_slice(&idat);
        meta_body.extend_from_slice(&iloc);
        let meta = make_full_box(b"meta", 0, [0, 0, 0], &meta_body);

        let mdat = make_box(b"mdat", b"AAAABBBBCCCC");

        let mut file = Vec::new();
        file.extend_from_slice(&ftyp);
        file.extend_from_slice(&meta);
        file.extend_from_slice(&mdat);
        file
    }

    #[test]
    fn parses_grid_idat_tiles_and_thumbnail() {
        let data = build_synthetic_grid_heic(false);
        let mut cursor = Cursor::new(data);
        let table = parse_item_table(&mut cursor).unwrap();

        assert_eq!(table.major_brand, BRAND_HEIC);
        assert_eq!(table.primary_item_id, 1);
        assert_eq!(table.thumbnail_item_id, Some(4));

        let grid = table.primary_grid.as_ref().unwrap();
        assert_eq!(grid.rows, 1);
        assert_eq!(grid.columns, 2);
        assert_eq!(grid.output_width, 1000);
        assert_eq!(grid.output_height, 500);
        assert_eq!(grid.tile_item_ids, vec![2, 3]);

        assert_eq!(table.read_item_bytes(&mut cursor, 2, 64).unwrap(), b"AAAA");
        assert_eq!(table.read_item_bytes(&mut cursor, 3, 64).unwrap(), b"BBBB");
        assert_eq!(table.read_item_bytes(&mut cursor, 4, 64).unwrap(), b"CCCC");
    }

    #[test]
    fn rejects_out_of_bounds_iloc_extent() {
        let data = build_synthetic_grid_heic(true);
        let err = parse_item_table(&mut Cursor::new(data)).unwrap_err();
        assert!(matches!(err, HeifError::UnexpectedEof { .. }));
    }
}
