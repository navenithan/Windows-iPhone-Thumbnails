//! Safe `std::io::Read` + `std::io::Seek` adapter over a Windows COM `IStream`.
//!
//! Windows Imaging Component (`IWICBitmapDecoder`) and Windows File Explorer's
//! Shell Thumbnail Providers (`IInitializeWithStream`) hand us an OS-owned COM
//! `IStream` rather than a filesystem path so extensions can run inside a sandboxed
//! `dllhost.exe` process without direct disk access.
//!
//! This module bridges `IStream` to Rust's standard `Read` and `Seek` traits
//! (conceptually similar to wrapping a native handle in a Java `SeekableByteChannel`)
//! so `heif_parser` and `mf_decoder` can stream directly from the OS handle with
//! zero full-file buffering.

use std::io::{self, Read, Seek, SeekFrom};

use windows::Win32::System::Com::{IStream, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET};

/// `Send`-capable ownership wrapper around a COM `IStream` pointer.
///
/// # Why a Wrapper Is Needed
/// Raw COM interface pointers in `windows-rs` do not implement Rust's `Send` trait
/// by default because COM threading apartments restrict unsynchronized cross-thread
/// use. All COM objects in this crate store `ComStream` inside a `Mutex`, ensuring
/// every `Seek` + `Read` sequence is strictly serialized and never accessed
/// concurrently from two threads.
pub struct ComStream(IStream);

// SAFETY: WIC and Shell `IStream` implementations passed into `Initialize` /
// `QueryCapability` are agile/marshaled file/memory streams, and every call on
// `ComStream` is serialized behind a `Mutex` so it is never accessed concurrently.
unsafe impl Send for ComStream {}

impl ComStream {
    /// Wraps an owned COM `IStream` handle.
    ///
    /// Ownership of the COM reference count is moved into `ComStream`; when
    /// `ComStream` is dropped, `IStream`'s `Drop` automatically calls `IUnknown::Release`.
    ///
    /// # Arguments
    /// - `stream`: An owned COM `IStream` obtained from WIC or `IInitializeWithStream`.
    ///
    /// # Returns
    /// A new [`ComStream`] ready to be stored inside a `Mutex`.
    #[must_use]
    pub fn new(stream: IStream) -> Self {
        Self(stream)
    }

    /// Borrows this stream as a zero-allocation [`IStreamReader`] implementing `Read + Seek`.
    ///
    /// Taking `&mut self` requires the caller to hold exclusive access (typically via
    /// a `MutexGuard`), preventing interleaved seeks or reads from competing callers.
    ///
    /// # Returns
    /// A borrowed [`IStreamReader`] whose lifetime is tied to `&mut self`.
    pub fn as_reader(&mut self) -> IStreamReader<'_> {
        IStreamReader { stream: &self.0 }
    }

    /// Returns a shared reference to the underlying COM `IStream`.
    ///
    /// Used when passing the stream directly to Windows APIs such as Media Foundation's
    /// `MFCreateMFByteStreamOnStream` (in `MovThumbnailProvider`).
    ///
    /// # Returns
    /// Borrowed `&IStream` handle without cloning or altering its COM refcount.
    #[must_use]
    pub fn raw(&self) -> &IStream {
        &self.0
    }
}

/// Borrowed `std::io::Read` + `std::io::Seek` adapter over a COM `&IStream`.
///
/// The lifetime parameter `'a` guarantees this adapter cannot outlive the borrowed
/// `IStream` (zero reference-count churn and zero heap allocation).
pub struct IStreamReader<'a> {
    /// Borrowed COM `IStream` backing every `read` and `seek` call.
    stream: &'a IStream,
}

impl<'a> IStreamReader<'a> {
    /// Creates a borrowed reader from an existing COM `&IStream`.
    ///
    /// # Arguments
    /// - `stream`: Borrowed COM `IStream` reference valid for lifetime `'a`.
    ///
    /// # Returns
    /// A new [`IStreamReader`] positioned at whatever cursor offset `stream` currently holds.
    #[must_use]
    pub fn new(stream: &'a IStream) -> Self {
        Self { stream }
    }

    /// Queries the current byte offset of the stream without moving the cursor.
    ///
    /// Delegates to `Seek::stream_position` (`SeekFrom::Current(0)`).
    ///
    /// # Returns
    /// Current cursor offset in bytes from the start of the stream.
    ///
    /// # Errors
    /// Returns an `io::Error` wrapping the raw COM `HRESULT` if `IStream::Seek` fails.
    pub fn current_position(&mut self) -> io::Result<u64> {
        self.stream_position()
    }
}

impl Read for IStreamReader<'_> {
    /// Reads up to `buf.len()` bytes from the COM `IStream` into `buf`.
    ///
    /// Caps individual COM calls at `u32::MAX` because Win32 `IStream::Read` takes a
    /// 32-bit byte count (`cb`). Both `S_OK` and `S_FALSE` (short read at EOF) are
    /// treated as success; `0` bytes read signals EOF per Rust's `Read` contract.
    ///
    /// # Arguments
    /// - `buf`: Mutable destination byte slice to fill from the stream.
    ///
    /// # Returns
    /// The number of bytes actually read (`0` on empty `buf` or end-of-stream).
    ///
    /// # Errors
    /// Returns `io::Error` carrying the raw Win32/COM `HRESULT` if `IStream::Read` fails,
    /// or `InvalidData` if the returned byte count cannot fit in `usize`.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let to_read = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let mut bytes_read: u32 = 0;

        // SAFETY: `buf.as_mut_ptr()` is valid for `to_read` writable bytes during `IStream::Read`.
        let hr = unsafe {
            self.stream
                .Read(buf.as_mut_ptr().cast(), to_read, Some(&mut bytes_read))
        };
        if hr.is_err() {
            return Err(io::Error::from_raw_os_error(hr.0));
        }

        usize::try_from(bytes_read)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "IStream read count overflow"))
    }
}

impl Seek for IStreamReader<'_> {
    /// Repositions the COM `IStream` cursor according to `pos`.
    ///
    /// Maps Rust's [`SeekFrom`] variants to COM's `STREAM_SEEK_SET`, `STREAM_SEEK_CUR`,
    /// and `STREAM_SEEK_END` origins.
    ///
    /// # Arguments
    /// - `pos`: Target offset relative to start (`u64`), current position (`i64`),
    ///   or end (`i64`) of the stream.
    ///
    /// # Returns
    /// The new absolute byte offset from the start of the stream.
    ///
    /// # Errors
    /// - `io::ErrorKind::InvalidInput`: `SeekFrom::Start(offset)` exceeds `i64::MAX`
    ///   (COM's `LARGE_INTEGER` displacement is signed 64-bit).
    /// - Raw OS `io::Error`: `IStream::Seek` returned a failing `HRESULT`.
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let (delta, origin) = match pos {
            SeekFrom::Start(offset) => {
                let d = i64::try_from(offset).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "seek offset exceeds i64::MAX")
                })?;
                (d, STREAM_SEEK_SET)
            }
            SeekFrom::Current(offset) => (offset, STREAM_SEEK_CUR),
            SeekFrom::End(offset) => (offset, STREAM_SEEK_END),
        };

        let mut new_pos: u64 = 0;
        // SAFETY: `new_pos` is a valid out-parameter for `IStream::Seek`.
        unsafe { self.stream.Seek(delta, origin, Some(&mut new_pos)) }
            .map_err(|err| io::Error::from_raw_os_error(err.code().0))?;

        Ok(new_pos)
    }
}

/// RAII scope guard that saves and restores a COM `IStream`'s seek position on drop.
///
/// Used in `HeicWicDecoder::QueryCapability` because the WIC specification requires
/// capability probes to leave the caller's stream cursor untouched, even when parsing
/// fails or returns early. For Java developers, this plays the same role as a
/// `try-with-resources` `AutoCloseable` wrapper, enforced deterministically by Rust's
/// `Drop` trait.
pub struct StreamPosGuard<'a> {
    /// Borrowed COM stream whose cursor will be rewound on drop.
    stream: &'a IStream,
    /// Original absolute byte offset captured when the guard was created.
    saved_pos: u64,
}

impl<'a> StreamPosGuard<'a> {
    /// Captures the current seek offset of `stream` and returns a guard that restores it on drop.
    ///
    /// # Arguments
    /// - `stream`: Borrowed COM `IStream` whose current position should be preserved.
    ///
    /// # Returns
    /// A [`StreamPosGuard`] holding the original byte offset.
    ///
    /// # Errors
    /// Returns an `io::Error` if querying the initial position via `IStream::Seek` fails.
    pub fn save(stream: &'a IStream) -> io::Result<Self> {
        let mut reader = IStreamReader::new(stream);
        let saved_pos = reader.current_position()?;
        Ok(Self { stream, saved_pos })
    }
}

impl Drop for StreamPosGuard<'_> {
    /// Best-effort restores the saved byte offset when the guard leaves scope.
    ///
    /// Errors during seek restoration are intentionally ignored because Rust `Drop`
    /// implementations cannot return `Result` and must not panic across COM boundaries.
    fn drop(&mut self) {
        let mut reader = IStreamReader::new(self.stream);
        let _ = reader.seek(SeekFrom::Start(self.saved_pos));
    }
}
