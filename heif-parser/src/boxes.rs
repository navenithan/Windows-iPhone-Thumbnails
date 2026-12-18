//! Bounds-checked streaming ISO-BMFF (ISO/IEC 14496-12) box walker.
//!
//! An `.HEIC` file is structured as a tree of length-prefixed "boxes" (atoms),
//! each starting with a 32-bit big-endian size and a 4-byte ASCII type code
//! ([`FourCC`]). This module reads standard 8-byte boxes, 64-bit `largesize`
//! (`size == 1`) boxes, open-ended (`size == 0`) boxes, and `FullBox` headers
//! (`version` + 24-bit `flags`), recursively descending into HEIF container
//! boxes (`meta`, `iprp`, `ipco`, `iinf`, `iref`) without loading `mdat` media
//! payloads into memory.
//!
//! All functions accept generic `R: Read + Seek` streams (analogous to Java's
//! `RandomAccessFile` / `SeekableByteChannel`), so the same code works on
//! in-memory buffers, OS files, and COM `IStream` adapters.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};

use crate::error::{HeifError, Result};

/// Standard ISO-BMFF box header length (`size: u32` + `type: [u8; 4]`).
const MIN_BOX_HEADER_SIZE: u64 = 8;
/// Extended 64-bit box header length (`size == 1` + `type` + `largesize: u64`).
const LARGE_BOX_HEADER_SIZE: u64 = 16;
/// Extra length of the `usertype` UUID payload in a `uuid` box header.
const UUID_EXT_SIZE: u64 = 16;
/// FullBox header length (`version: u8` + `flags: [u8; 3]`).
const FULL_BOX_HEADER_SIZE: u64 = 4;

/// Maximum container recursion depth to prevent stack overflow on hostile input.
pub const MAX_BOX_DEPTH: usize = 32;
/// Maximum total boxes parsed from a single file to prevent CPU/memory DoS.
pub const MAX_BOX_COUNT: usize = 65_536;

/// 4-byte ISO-BMFF box type or brand identifier (Four-Character Code).
///
/// Implemented as a Rust "newtype" tuple struct around `[u8; 4]` — it has zero
/// runtime overhead compared to a raw 4-byte array, while preventing accidental
/// mixing with arbitrary byte arrays and providing ASCII-friendly `Display`/`Debug`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FourCC(pub [u8; 4]);

impl FourCC {
    /// File type and compatible brands (`ftyp`).
    pub const FTYP: Self = Self(*b"ftyp");
    /// Top-level HEIF metadata container (`meta`).
    pub const META: Self = Self(*b"meta");
    /// Metadata handler declaration (`hdlr`, expected to be `pict` for HEIF).
    pub const HDLR: Self = Self(*b"hdlr");
    /// Primary item ID (`pitm`).
    pub const PITM: Self = Self(*b"pitm");
    /// Item information container (`iinf`).
    pub const IINF: Self = Self(*b"iinf");
    /// Individual item info entry (`infe`) inside `iinf`.
    pub const INFE: Self = Self(*b"infe");
    /// Item reference container (`iref`).
    pub const IREF: Self = Self(*b"iref");
    /// Item properties container (`iprp`) holding `ipco` and `ipma`.
    pub const IPRP: Self = Self(*b"iprp");
    /// Item property definitions container (`ipco`).
    pub const IPCO: Self = Self(*b"ipco");
    /// Item property associations table (`ipma`).
    pub const IPMA: Self = Self(*b"ipma");
    /// Item byte locations table (`iloc`).
    pub const ILOC: Self = Self(*b"iloc");
    /// Inline item data box (`idat`) inside `meta` (commonly holds `grid` descriptors).
    pub const IDAT: Self = Self(*b"idat");
    /// Media data box (`mdat`) holding raw HEVC tile and thumbnail bitstreams.
    pub const MDAT: Self = Self(*b"mdat");
    /// Image spatial extents property (`ispe` — coded width & height).
    pub const ISPE: Self = Self(*b"ispe");
    /// Image counter-clockwise rotation property (`irot`).
    pub const IROT: Self = Self(*b"irot");
    /// Image mirror transform property (`imir`).
    pub const IMIR: Self = Self(*b"imir");
    /// HEVC decoder configuration record property (`hvcC` — VPS/SPS/PPS & NALU length size).
    pub const HVCC: Self = Self(*b"hvcC");
    /// Color information property (`colr`).
    pub const COLR: Self = Self(*b"colr");
    /// Derived image reference (`dimg` — links a `grid` item to its tile items).
    pub const DIMG: Self = Self(*b"dimg");
    /// Thumbnail reference (`thmb` — links a thumbnail item to the primary image).
    pub const THMB: Self = Self(*b"thmb");
    /// Extended user-type box (`uuid`, adds a 16-byte UUID to the box header).
    pub const UUID: Self = Self(*b"uuid");

    /// Creates a [`FourCC`] from 4 raw bytes.
    ///
    /// # Arguments
    /// * `bytes` - Exact 4-byte ASCII/binary tag (e.g., `*b"ftyp"`).
    ///
    /// # Returns
    /// A `Copy` [`FourCC`] value usable in `const` contexts and `match` arms.
    #[must_use]
    pub const fn new(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }

    /// Returns the underlying 4-byte array.
    ///
    /// # Returns
    /// The raw `[u8; 4]` tag bytes.
    #[must_use]
    pub const fn bytes(self) -> [u8; 4] {
        self.0
    }
}

impl fmt::Display for FourCC {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for &b in &self.0 {
            if b.is_ascii_graphic() || b == b' ' {
                write!(f, "{}", char::from(b))?;
            } else {
                write!(f, "\\x{b:02X}")?;
            }
        }
        Ok(())
    }
}

impl fmt::Debug for FourCC {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FourCC(\"{self}\")")
    }
}

/// Parsed ISO-BMFF `FullBox` header (`version` + 24-bit `flags`).
///
/// Many ISO-BMFF boxes (`meta`, `pitm`, `iinf`, `infe`, `iloc`, `ispe`, `ipma`,
/// `iref`) extend the base 8-byte header with a 1-byte version and 3-byte bitfield.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullBoxHeader {
    /// Box format version (determines integer widths, e.g., 16-bit vs 32-bit item IDs).
    pub version: u8,
    /// 24-bit flags stored in big-endian byte order.
    pub flags: [u8; 3],
}

impl FullBoxHeader {
    /// Returns the 24-bit flags packed into the lower 24 bits of a `u32`.
    ///
    /// # Returns
    /// Unsigned integer in `0..=0x00FF_FFFF` for convenient bitmask checks (e.g., `flags_u32() & 1`).
    #[must_use]
    pub const fn flags_u32(self) -> u32 {
        ((self.flags[0] as u32) << 16) | ((self.flags[1] as u32) << 8) | (self.flags[2] as u32)
    }
}

/// Bounds-validated header of a single ISO-BMFF box.
///
/// All offsets and sizes are verified against the enclosing parent box (or file
/// length) when constructed by [`read_box_header`], so downstream parsers can
/// safely seek to [`BoxHeader::payload_offset`] without risking out-of-bounds reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxHeader {
    /// 4-byte box type (`ftyp`, `meta`, `mdat`, etc.).
    pub box_type: FourCC,
    /// Absolute byte offset in the stream where this box starts.
    pub offset: u64,
    /// Total size of this box in bytes, including its header.
    pub size: u64,
    /// Size of the box header in bytes (`8`, `16`, `24`, or `32`).
    pub header_size: u64,
}

impl BoxHeader {
    /// Byte offset where the box payload begins (immediately after the header).
    ///
    /// # Returns
    /// Absolute byte offset `offset + header_size` (saturating on overflow).
    #[must_use]
    pub fn payload_offset(&self) -> u64 {
        self.offset.saturating_add(self.header_size)
    }

    /// Length of the box payload in bytes (`size - header_size`).
    ///
    /// # Returns
    /// Number of payload bytes following the box header (excluding any `FullBox` header).
    #[must_use]
    pub fn payload_size(&self) -> u64 {
        self.size.saturating_sub(self.header_size)
    }

    /// Exclusive byte offset where this box ends (`offset + size`).
    ///
    /// # Returns
    /// Byte offset immediately following this box, which is also the start of the next sibling box.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.offset.saturating_add(self.size)
    }
}

/// A parsed box node in the ISO-BMFF tree.
///
/// Leaf boxes (like `mdat`, `iloc`, `hvcC`) have an empty `children` vector and
/// are parsed on demand by [`crate::items`] or [`crate::props`] using `header` bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxNode {
    /// Header metadata and validated stream bounds for this box.
    pub header: BoxHeader,
    /// Populated when this box is a `FullBox` container (`meta`, `iinf`, `iref`).
    pub full_box: Option<FullBoxHeader>,
    /// Nested child boxes for known HEIF containers (`meta`, `iprp`, `ipco`, `iinf`, `iref`).
    pub children: Vec<BoxNode>,
}

/// Returns the total byte length of a seekable stream without changing its position.
///
/// Used at the start of container parsing to establish the root upper bound for
/// all box headers and `iloc` extents.
///
/// # Arguments
/// * `reader` - Any seekable stream (`Seek`). Its cursor is saved and restored.
///
/// # Returns
/// Total length of the stream in bytes.
///
/// # Errors
/// Returns [`HeifError::Io`] if seeking to the end or restoring the original position fails.
pub fn stream_len<R: Seek>(reader: &mut R) -> Result<u64> {
    let current = reader.stream_position()?;
    let end = reader.seek(SeekFrom::End(0))?;
    reader.seek(SeekFrom::Start(current))?;
    Ok(end)
}

/// Reads exactly `N` bytes into a stack-allocated fixed-size array.
///
/// Converts `io::ErrorKind::UnexpectedEof` into [`HeifError::UnexpectedEof`]
/// tagged with the starting byte offset so truncated files produce clean diagnostics.
/// Uses a Rust const generic (`const N: usize`) to avoid heap allocation.
///
/// # Arguments
/// * `reader` - Input byte stream positioned at `offset`.
/// * `offset` - Stream byte offset reported in [`HeifError::UnexpectedEof`] on short read.
///
/// # Returns
/// Fixed-size array `[u8; N]` filled from `reader`.
///
/// # Errors
/// * [`HeifError::UnexpectedEof`] if fewer than `N` bytes remain in `reader`.
/// * [`HeifError::Io`] for any other underlying read failure.
pub fn read_exact_array<R: Read, const N: usize>(
    reader: &mut R,
    offset: u64,
) -> Result<[u8; N]> {
    let mut buf = [0u8; N];
    match reader.read_exact(&mut buf) {
        Ok(()) => Ok(buf),
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
            Err(HeifError::UnexpectedEof { offset })
        }
        Err(err) => Err(HeifError::Io(err)),
    }
}

/// Reads and validates a single ISO-BMFF box header at `offset`, constrained to `parent_end`.
///
/// Handles all ISO/IEC 14496-12 box header encodings:
/// - `size == 0`: box extends through `parent_end`.
/// - `size == 1`: 64-bit `largesize` follows the 8-byte header (16-byte header total).
/// - `box_type == "uuid"`: adds a 16-byte extended `usertype` UUID to `header_size`.
///
/// # Arguments
/// * `reader` - Seekable input stream; will be seeked to `offset`.
/// * `offset` - Zero-based byte offset where the box begins.
/// * `parent_end` - Exclusive byte boundary of the enclosing container (or total file length).
///
/// # Returns
/// A validated [`BoxHeader`] whose `[offset, end)` interval is guaranteed to lie within `parent_end`
/// and have `size >= header_size >= 8`.
///
/// # Errors
/// * [`HeifError::InvalidBox`] if `offset > parent_end`, declared size is smaller than the header,
///   or offset arithmetic overflows `u64`.
/// * [`HeifError::UnexpectedEof`] if the header or declared box extends past `parent_end`.
/// * [`HeifError::Io`] on underlying seek/read failures.
pub fn read_box_header<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    parent_end: u64,
) -> Result<BoxHeader> {
    let available = parent_end.checked_sub(offset).ok_or(HeifError::InvalidBox {
        offset,
        reason: "box offset exceeds parent boundary",
    })?;

    if available < MIN_BOX_HEADER_SIZE {
        return Err(HeifError::UnexpectedEof { offset });
    }

    reader.seek(SeekFrom::Start(offset))?;
    let head = read_exact_array::<_, 8>(reader, offset)?;
    let size32 = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let box_type = FourCC::new([head[4], head[5], head[6], head[7]]);

    let (mut header_size, total_size) = match size32 {
        0 => (MIN_BOX_HEADER_SIZE, available),
        1 => {
            if available < LARGE_BOX_HEADER_SIZE {
                return Err(HeifError::UnexpectedEof {
                    offset: offset.saturating_add(MIN_BOX_HEADER_SIZE),
                });
            }
            let large_bytes =
                read_exact_array::<_, 8>(reader, offset.saturating_add(MIN_BOX_HEADER_SIZE))?;
            let large_size = u64::from_be_bytes(large_bytes);
            if large_size < LARGE_BOX_HEADER_SIZE {
                return Err(HeifError::InvalidBox {
                    offset,
                    reason: "64-bit largesize is smaller than 16-byte extended header",
                });
            }
            (LARGE_BOX_HEADER_SIZE, large_size)
        }
        small if u64::from(small) < MIN_BOX_HEADER_SIZE => {
            return Err(HeifError::InvalidBox {
                offset,
                reason: "box size is smaller than 8-byte header",
            });
        }
        normal => (MIN_BOX_HEADER_SIZE, u64::from(normal)),
    };

    if box_type == FourCC::UUID {
        header_size = header_size
            .checked_add(UUID_EXT_SIZE)
            .ok_or(HeifError::InvalidBox {
                offset,
                reason: "uuid box header size overflow",
            })?;
        if total_size < header_size {
            return Err(HeifError::InvalidBox {
                offset,
                reason: "uuid box size is smaller than header plus 16-byte usertype",
            });
        }
    }

    let end = offset
        .checked_add(total_size)
        .ok_or(HeifError::InvalidBox {
            offset,
            reason: "box end offset overflow",
        })?;

    if end > parent_end {
        return Err(HeifError::UnexpectedEof { offset: parent_end });
    }

    Ok(BoxHeader {
        box_type,
        offset,
        size: total_size,
        header_size,
    })
}

/// Reads the 4-byte `FullBox` header (`version` + `flags`) at the start of `header`'s payload.
///
/// # Arguments
/// * `reader` - Seekable input stream; will be seeked to `header.payload_offset()`.
/// * `header` - Previously validated [`BoxHeader`] of a `FullBox`.
///
/// # Returns
/// The parsed [`FullBoxHeader`] containing `version` and 3-byte `flags`.
///
/// # Errors
/// * [`HeifError::InvalidBox`] if `header.payload_size() < 4`.
/// * [`HeifError::UnexpectedEof`] or [`HeifError::Io`] if seeking or reading the 4 bytes fails.
pub fn read_full_box_header<R: Read + Seek>(
    reader: &mut R,
    header: &BoxHeader,
) -> Result<FullBoxHeader> {
    if header.payload_size() < FULL_BOX_HEADER_SIZE {
        return Err(HeifError::InvalidBox {
            offset: header.offset,
            reason: "full box payload smaller than 4-byte version/flags header",
        });
    }

    let payload_offset = header.payload_offset();
    reader.seek(SeekFrom::Start(payload_offset))?;
    let bytes = read_exact_array::<_, 4>(reader, payload_offset)?;
    Ok(FullBoxHeader {
        version: bytes[0],
        flags: [bytes[1], bytes[2], bytes[3]],
    })
}

/// Parses the complete top-level and HEIF-nested ISO-BMFF box tree from `reader`.
///
/// Entry point for structural inspection (used by `cli-harness` and internally by
/// [`crate::parse_item_table`] and [`crate::parse_heic`]). Only headers and container
/// boxes are traversed; bulk media (`mdat`) is skipped in O(1) via seeking.
///
/// # Arguments
/// * `reader` - Seekable stream containing the `.HEIC` / ISO-BMFF data.
///
/// # Returns
/// Ordered list of top-level [`BoxNode`]s (typically `ftyp`, `meta`, `mdat`), with
/// recognized HEIF containers recursively populated in `children`.
///
/// # Errors
/// * [`HeifError::UnexpectedEof`] if the stream is empty or any box is truncated.
/// * [`HeifError::InvalidBox`] if any header is malformed or exceeds [`MAX_BOX_DEPTH`] / [`MAX_BOX_COUNT`].
/// * [`HeifError::Io`] on underlying stream errors.
pub fn parse_box_tree<R: Read + Seek>(reader: &mut R) -> Result<Vec<BoxNode>> {
    let total_len = stream_len(reader)?;
    if total_len == 0 {
        return Err(HeifError::UnexpectedEof { offset: 0 });
    }

    let mut box_count = 0usize;
    parse_children(reader, 0, total_len, 0, &mut box_count)
}

/// Describes how the generic box walker should descend into a box's payload.
enum ContainerKind {
    /// Leaf box — do not descend into payload during generic box walking.
    Leaf,
    /// Plain container box (`iprp`, `ipco`): child boxes start immediately at `payload_offset`.
    Plain,
    /// FullBox container (`meta`, `iref`): 4-byte `FullBoxHeader` followed by child boxes.
    FullBox,
    /// `iinf` FullBox: 4-byte `FullBoxHeader` + `entry_count` (`u16` if v0, `u32` if v1+)
    /// followed by `infe` child boxes.
    ItemInfo,
}

/// Maps a box's [`FourCC`] to its container descent strategy for HEIF files.
///
/// # Arguments
/// * `box_type` - 4-byte box type identifier.
///
/// # Returns
/// How [`parse_children`] should skip header fields (if any) before recursing into children.
fn container_kind(box_type: FourCC) -> ContainerKind {
    match box_type {
        FourCC::IPRP | FourCC::IPCO => ContainerKind::Plain,
        FourCC::META | FourCC::IREF => ContainerKind::FullBox,
        FourCC::IINF => ContainerKind::ItemInfo,
        _ => ContainerKind::Leaf,
    }
}

/// Recursively parses sibling ISO-BMFF boxes within the byte range `[start, end)`.
///
/// Enforces [`MAX_BOX_DEPTH`] and [`MAX_BOX_COUNT`] DoS limits and guarantees forward
/// progress on every iteration because [`read_box_header`] enforces `size >= 8`.
///
/// # Arguments
/// * `reader` - Seekable input stream.
/// * `start` - Inclusive starting byte offset of the first child box.
/// * `end` - Exclusive ending byte boundary of the enclosing container.
/// * `depth` - Current recursion depth (0 at file root).
/// * `box_count` - Shared mutable counter of total boxes parsed across the file.
///
/// # Returns
/// Vector of parsed sibling [`BoxNode`]s covering `[start, end)`.
///
/// # Errors
/// Propagates [`HeifError::InvalidBox`], [`HeifError::UnexpectedEof`], or [`HeifError::Io`].
fn parse_children<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    depth: usize,
    box_count: &mut usize,
) -> Result<Vec<BoxNode>> {
    if depth > MAX_BOX_DEPTH {
        return Err(HeifError::InvalidBox {
            offset: start,
            reason: "container nesting exceeds maximum allowed depth",
        });
    }

    let mut nodes = Vec::new();
    let mut cursor = start;

    while cursor < end {
        *box_count = box_count
            .checked_add(1)
            .filter(|&count| count <= MAX_BOX_COUNT)
            .ok_or(HeifError::InvalidBox {
                offset: cursor,
                reason: "box count exceeds safety limit",
            })?;

        let header = read_box_header(reader, cursor, end)?;
        let box_end = header.end();

        let (full_box, children) = match container_kind(header.box_type) {
            ContainerKind::Leaf => (None, Vec::new()),
            ContainerKind::Plain => {
                let kids = parse_children(
                    reader,
                    header.payload_offset(),
                    box_end,
                    depth.saturating_add(1),
                    box_count,
                )?;
                (None, kids)
            }
            ContainerKind::FullBox => {
                let fb = read_full_box_header(reader, &header)?;
                let child_start = header
                    .payload_offset()
                    .checked_add(FULL_BOX_HEADER_SIZE)
                    .ok_or(HeifError::InvalidBox {
                        offset: header.offset,
                        reason: "full box child start overflow",
                    })?;
                let kids = parse_children(
                    reader,
                    child_start,
                    box_end,
                    depth.saturating_add(1),
                    box_count,
                )?;
                (Some(fb), kids)
            }
            ContainerKind::ItemInfo => {
                let fb = read_full_box_header(reader, &header)?;
                let count_field_size: u64 = if fb.version == 0 { 2 } else { 4 };
                let count_offset = header
                    .payload_offset()
                    .checked_add(FULL_BOX_HEADER_SIZE)
                    .ok_or(HeifError::InvalidBox {
                        offset: header.offset,
                        reason: "iinf entry_count offset overflow",
                    })?;
                let child_start = count_offset
                    .checked_add(count_field_size)
                    .ok_or(HeifError::InvalidBox {
                        offset: header.offset,
                        reason: "iinf child start overflow",
                    })?;
                if child_start > box_end {
                    return Err(HeifError::InvalidBox {
                        offset: header.offset,
                        reason: "iinf payload smaller than FullBox header plus entry_count",
                    });
                }
                let kids = parse_children(
                    reader,
                    child_start,
                    box_end,
                    depth.saturating_add(1),
                    box_count,
                )?;
                (Some(fb), kids)
            }
        };

        nodes.push(BoxNode {
            header,
            full_box,
            children,
        });

        // Guaranteed strictly increasing because `header.size >= MIN_BOX_HEADER_SIZE` (8).
        cursor = box_end;
    }

    Ok(nodes)
}

/// Formats a parsed box tree as an indented human-readable listing.
///
/// Used by `cli-harness` to dump `.HEIC` container structure for debugging.
///
/// # Arguments
/// * `nodes` - Slice of top-level [`BoxNode`]s returned by [`parse_box_tree`].
///
/// # Returns
/// Multi-line formatted string showing each box's FourCC, offset, size, payload size,
/// and optional `FullBox` version/flags.
#[must_use]
pub fn format_box_tree(nodes: &[BoxNode]) -> String {
    let mut out = String::new();
    format_nodes(nodes, 0, &mut out);
    out
}

/// Recursive helper for [`format_box_tree`] that appends indented lines into `out`.
///
/// # Arguments
/// * `nodes` - Sibling nodes at the current indentation level.
/// * `depth` - Nesting level (2 spaces per level).
/// * `out` - Destination string buffer mutated in place.
fn format_nodes(nodes: &[BoxNode], depth: usize, out: &mut String) {
    use std::fmt::Write as _;

    for node in nodes {
        for _ in 0..depth {
            out.push_str("  ");
        }

        let _ = write!(
            out,
            "{}  offset={}  size={}  payload={}",
            node.header.box_type,
            node.header.offset,
            node.header.size,
            node.header.payload_size()
        );

        if let Some(fb) = node.full_box {
            let _ = write!(out, "  (v={}, flags=0x{:06X})", fb.version, fb.flags_u32());
        }

        out.push('\n');
        format_nodes(&node.children, depth.saturating_add(1), out);
    }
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

    #[test]
    fn walks_nested_heif_containers_including_iinf_entry_count() {
        let hdlr = make_full_box(b"hdlr", 0, [0, 0, 0], b"pict");
        let infe = make_full_box(b"infe", 2, [0, 0, 0], b"\x00\x01\x00\x00grid");

        let mut iinf_body = Vec::new();
        iinf_body.extend_from_slice(&1u16.to_be_bytes()); // entry_count = 1 (v0)
        iinf_body.extend_from_slice(&infe);
        let iinf = make_full_box(b"iinf", 0, [0, 0, 0], &iinf_body);

        let dimg = make_box(b"dimg", b"\x00\x01\x00\x01\x00\x02");
        let iref = make_full_box(b"iref", 0, [0, 0, 0], &dimg);

        let ispe = make_full_box(b"ispe", 0, [0, 0, 0], &[0, 0, 1, 0, 0, 0, 1, 0]);
        let ipco = make_box(b"ipco", &ispe);
        let ipma = make_full_box(b"ipma", 0, [0, 0, 0], &[0, 0, 0, 0]);
        let mut iprp_payload = Vec::new();
        iprp_payload.extend_from_slice(&ipco);
        iprp_payload.extend_from_slice(&ipma);
        let iprp = make_box(b"iprp", &iprp_payload);

        let mut meta_body = Vec::new();
        meta_body.extend_from_slice(&hdlr);
        meta_body.extend_from_slice(&iinf);
        meta_body.extend_from_slice(&iref);
        meta_body.extend_from_slice(&iprp);
        let meta = make_full_box(b"meta", 0, [0, 0, 0], &meta_body);

        let ftyp = make_box(b"ftyp", b"heic\x00\x00\x00\x00mif1heic");
        let mdat = make_box(b"mdat", &[0x11, 0x22, 0x33, 0x44]);

        let mut file = Vec::new();
        file.extend_from_slice(&ftyp);
        file.extend_from_slice(&meta);
        file.extend_from_slice(&mdat);

        let tree = parse_box_tree(&mut Cursor::new(file)).unwrap();
        assert_eq!(tree.len(), 3);
        assert_eq!(tree[0].header.box_type, FourCC::FTYP);
        assert_eq!(tree[1].header.box_type, FourCC::META);
        assert_eq!(tree[2].header.box_type, FourCC::MDAT);

        let meta_children = &tree[1].children;
        assert_eq!(meta_children.len(), 4);
        assert_eq!(meta_children[0].header.box_type, FourCC::HDLR);
        assert_eq!(meta_children[1].header.box_type, FourCC::IINF);
        assert_eq!(meta_children[1].children.len(), 1);
        assert_eq!(meta_children[1].children[0].header.box_type, FourCC::INFE);
        assert_eq!(meta_children[2].header.box_type, FourCC::IREF);
        assert_eq!(meta_children[2].children[0].header.box_type, FourCC::DIMG);
        assert_eq!(meta_children[3].header.box_type, FourCC::IPRP);
        assert_eq!(meta_children[3].children[0].header.box_type, FourCC::IPCO);
        assert_eq!(
            meta_children[3].children[0].children[0].header.box_type,
            FourCC::ISPE
        );
    }

    #[test]
    fn supports_64bit_largesize_and_size_zero_to_eof() {
        let mut file = Vec::new();

        // Box 1: size == 1 (64-bit largesize = 20 bytes: 16-byte header + 4-byte payload)
        file.extend_from_slice(&1u32.to_be_bytes());
        file.extend_from_slice(b"free");
        file.extend_from_slice(&20u64.to_be_bytes());
        file.extend_from_slice(b"ABCD");

        // Box 2: size == 0 (extends to EOF: 8-byte header + 5-byte payload = 13 bytes)
        file.extend_from_slice(&0u32.to_be_bytes());
        file.extend_from_slice(b"mdat");
        file.extend_from_slice(b"12345");

        let tree = parse_box_tree(&mut Cursor::new(file)).unwrap();
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].header.header_size, 16);
        assert_eq!(tree[0].header.size, 20);
        assert_eq!(tree[0].header.payload_size(), 4);

        assert_eq!(tree[1].header.box_type, FourCC::MDAT);
        assert_eq!(tree[1].header.offset, 20);
        assert_eq!(tree[1].header.size, 13);
        assert_eq!(tree[1].header.payload_size(), 5);
    }

    #[test]
    fn rejects_invalid_small_box_size() {
        // Declared size = 4 (smaller than 8-byte header) must never infinite-loop.
        let data = vec![0, 0, 0, 4, b'f', b't', b'y', b'p'];
        let err = parse_box_tree(&mut Cursor::new(data)).unwrap_err();
        assert!(matches!(err, HeifError::InvalidBox { offset: 0, .. }));
    }

    #[test]
    fn rejects_invalid_largesize_smaller_than_16() {
        let mut data = Vec::new();
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(b"mdat");
        data.extend_from_slice(&12u64.to_be_bytes());
        let err = parse_box_tree(&mut Cursor::new(data)).unwrap_err();
        assert!(matches!(err, HeifError::InvalidBox { offset: 0, .. }));
    }

    #[test]
    fn rejects_truncated_box_cleanly() {
        // Header claims 1000 bytes, but stream only has 16 bytes.
        let mut data = Vec::new();
        data.extend_from_slice(&1000u32.to_be_bytes());
        data.extend_from_slice(b"ftyp");
        data.extend_from_slice(b"heic0000");

        let err = parse_box_tree(&mut Cursor::new(data)).unwrap_err();
        assert!(matches!(err, HeifError::UnexpectedEof { offset: 16 }));
    }

    #[test]
    fn rejects_excessive_nesting_depth() {
        // Wrap `iprp` inside `iprp` deeper than MAX_BOX_DEPTH.
        let mut buf = make_box(b"free", &[]);
        for _ in 0..=(MAX_BOX_DEPTH + 1) {
            buf = make_box(b"iprp", &buf);
        }

        let err = parse_box_tree(&mut Cursor::new(buf)).unwrap_err();
        assert!(matches!(err, HeifError::InvalidBox { .. }));
    }
}
