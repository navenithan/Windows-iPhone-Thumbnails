//! Typed errors returned by the pure-Rust HEIF/HEIC container parser.
//!
//! Rust has no exceptions; instead, fallible functions return [`Result`]
//! (`std::result::Result<T, HeifError>`), analogous to Java checked exceptions
//! returned as a discriminated union. Callers propagate failures concisely with
//! the `?` operator, and `From<io::Error>` automatically wraps low-level I/O
//! failures into [`HeifError::Io`].

use std::fmt;
use std::io;

/// Convenience result alias for `heif-parser` operations.
///
/// Equivalent to `std::result::Result<T, HeifError>`, allowing signatures to
/// write `Result<ParsedHeic>` without repeating the error type.
pub type Result<T> = std::result::Result<T, HeifError>;

/// Errors encountered while reading or validating an ISO-BMFF / `.HEIC` stream.
///
/// Each variant carries structured context (such as exact byte offsets) so
/// callers and diagnostic tools can pinpoint corrupt or truncated containers
/// without string parsing.
#[derive(Debug)]
pub enum HeifError {
    /// Underlying OS or stream I/O error from the `Read`/`Seek` implementation.
    Io(io::Error),
    /// The input ended before a required box header, field, or payload finished.
    UnexpectedEof {
        /// Zero-based byte offset in the stream where the truncated read occurred.
        offset: u64,
    },
    /// A box header or payload violated ISO-BMFF / HEIF structural invariants
    /// (e.g., invalid size, out-of-bounds offset, overflow, or DoS limit exceeded).
    InvalidBox {
        /// Zero-based byte offset of the offending box or field.
        offset: u64,
        /// Short static human-readable description of the violation.
        reason: &'static str,
    },
    /// The file is well-formed ISO-BMFF but uses a feature, version, or brand
    /// this parser intentionally does not support.
    UnsupportedFormat(&'static str),
}

impl fmt::Display for HeifError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error while reading HEIC stream: {err}"),
            Self::UnexpectedEof { offset } => {
                write!(f, "unexpected end of file at byte offset {offset}")
            }
            Self::InvalidBox { offset, reason } => {
                write!(f, "invalid ISO-BMFF box at byte offset {offset}: {reason}")
            }
            Self::UnsupportedFormat(detail) => {
                write!(f, "unsupported HEIF/HEIC format: {detail}")
            }
        }
    }
}

impl std::error::Error for HeifError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::UnexpectedEof { .. }
            | Self::InvalidBox { .. }
            | Self::UnsupportedFormat(_) => None,
        }
    }
}

impl From<io::Error> for HeifError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn io_error_preserves_source() {
        let io_err = io::Error::new(io::ErrorKind::NotFound, "missing file");
        let heif_err = HeifError::from(io_err);
        assert!(heif_err.source().is_some());
        assert!(heif_err.to_string().contains("missing file"));
    }

    #[test]
    fn invalid_box_formats_offset_and_reason() {
        let err = HeifError::InvalidBox {
            offset: 64,
            reason: "box size smaller than header",
        };
        assert!(err.source().is_none());
        assert_eq!(
            err.to_string(),
            "invalid ISO-BMFF box at byte offset 64: box size smaller than header"
        );
    }
}
