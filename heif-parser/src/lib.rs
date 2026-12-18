//! Pure-Rust ISO-BMFF / `.HEIC` container parser.
//!
//! This crate is the first stage of the iPhone thumbnail pipeline: it parses raw
//! `.HEIC` container bytes into structured metadata and Annex-B `.h265` bitstreams
//! ready to feed into Windows Media Foundation (`mf-decoder`).
//!
//! # Parsing Pipeline
//! 1. [`boxes`]: Walks the hierarchical ISO-BMFF box tree (`ftyp`, `meta`, `iprp`, `mdat`).
//! 2. [`items`]: Resolves the primary item (`pitm`), item directory (`iinf`/`infe`),
//!    verified file/idat byte ranges (`iloc`), item references (`iref`), and `grid` layouts.
//! 3. [`props`]: Associates per-item properties (`ipco`/`ipma`) including display dimensions
//!    (`ispe`), orientation (`irot`/`imir`), and HEVC parameter sets (`hvcC`).
//! 4. [`annexb`]: Re-frames length-prefixed HEVC NALUs plus `hvcC` parameter sets into
//!    Annex-B (`00 00 00 01`) byte streams expected by Media Foundation's HEVC decoder.
//!
//! # Safety & Architectural Guarantees
//! Enforced at compile time via crate-level attributes:
//! - `#![forbid(unsafe_code)]`: zero `unsafe` anywhere in this crate.
//! - Zero panics in library code: `.unwrap()`, `.expect()`, and unchecked slice
//!   indexing (`buf[i]`) are denied outside `#[cfg(test)]` (similar to enforcing
//!   explicit `Optional` / checked bounds instead of throwing unchecked exceptions).
//! - Zero Win32/COM dependencies: testable on any host and trivially auditable.
//!
//! The `pub use` statements below re-export the primary types at the crate root so
//! downstream crates can import `heif_parser::parse_heic` directly.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
    )
)]

/// Length-prefixed HEVC NALU + `hvcC` to Annex-B (`.h265`) bitstream conversion.
pub mod annexb;
/// Streaming, bounds-checked ISO-BMFF box header and container tree walker.
pub mod boxes;
/// Typed parser error enum (`HeifError`) and crate-wide `Result<T>` alias.
pub mod error;
/// Item directory (`iinf`), byte locations (`iloc`), references (`iref`), and `grid` parser.
pub mod items;
/// Item property container (`ipco`), associations (`ipma`), and `hvcC` decoder config parser.
pub mod props;

pub use annexb::{
    ANNEX_B_START_CODE, AnnexBNaluInfo, MAX_HEVC_ITEM_BYTES, hevc_nal_type_name,
    hevc_nal_unit_type, scan_annex_b_nalus, to_annex_b,
};
pub use boxes::{
    BoxHeader, BoxNode, FourCC, FullBoxHeader, format_box_tree, parse_box_tree, read_box_header,
    read_full_box_header, stream_len,
};
pub use error::{HeifError, Result};
pub use items::{
    ByteRange, ConstructionMethod, HeifItemTable, ITEM_TYPE_GRID, ITEM_TYPE_HVC1, ImageGrid,
    ItemInfo, ItemLocation, ItemReference, parse_item_table, parse_item_table_from_tree,
};
pub use props::{
    Dimensions, HEVC_NAL_PPS, HEVC_NAL_SPS, HEVC_NAL_VPS, HevcConfig, ItemProperties, ItemProperty,
    MirrorAxis, ParsedHeic, Rotation, TransformOp, parse_heic, parse_hvcc_bytes,
};
