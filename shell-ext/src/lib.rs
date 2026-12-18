//! Thin Windows COM / WIC / Shell Extension adapter (`iphone_media_ext.dll`).
//!
//! This crate is the boundary between Windows' C-style COM (Component Object Model)
//! runtime and our pure-Rust parsing (`heif_parser`) and Media Foundation decoding
//! (`mf_decoder`) crates.
//!
//! # Exported COM Classes
//! Windows activates COM classes inside this DLL by looking up a 128-bit CLSID in
//! the Windows Registry, loading `iphone_media_ext.dll`, and calling
//! `DllGetClassObject`:
//! - [`CLSID_HEIC_WIC`] -> [`HeicWicDecoder`] (`IWICBitmapDecoder` for Windows Photos,
//!   WIC apps, and fallback thumbnailing)
//! - [`CLSID_HEIC_THUMB`] -> [`HeicThumbnailProvider`] (`IThumbnailProvider` for fast
//!   File Explorer `.HEIC` / `.HEIF` thumbnails inside `dllhost.exe`)
//! - [`CLSID_MOV_THUMB`] -> [`MovThumbnailProvider`] (`IThumbnailProvider` for fast
//!   File Explorer `.MOV` video thumbnails inside `dllhost.exe`)
//!
//! # DLL Entry Points & Lifecycle
//! Standard COM entry points are exported as `PRIVATE` via `exports.def`:
//! - `DllGetClassObject`: returns an `IClassFactory` for one of the CLSIDs above.
//! - `DllCanUnloadNow`: reports `S_OK` only when the atomic `OBJECT_COUNT` drops to `0`,
//!   telling COM it is safe to unload the DLL from memory.
//!
//! # Rust / Java Conceptual Notes
//! - COM does not use exceptions; every method returns a 32-bit `HRESULT` status code.
//!   Panic-inducing operations (`unwrap`, `expect`, unchecked indexing) are denied at
//!   compile time for non-test builds so we never unwind across an FFI boundary.
//! - The `windows::core::implement` macro generates the COM vtable, `QueryInterface`,
//!   and thread-safe `AddRef`/`Release` reference counting automatically, while Rust's
//!   `Drop` trait acts as a deterministic destructor that decrements `OBJECT_COUNT`.
//!
//! Deployment target: `C:\Program Files\TerasynMediaCodecs\iphone_media_ext.dll`.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
    )
)]

/// In-memory `IWICBitmapSource` implementation and bounds-checked `CopyPixels` blitting.
pub mod bitmap;
/// `IWICBitmapDecoder` implementation for `.HEIC` / `.HEIF` images.
pub mod decoder;
/// GDI top-down 32-bit BGRA `HBITMAP` (`CreateDIBSection`) builder for Shell thumbnails.
pub mod dib;
/// `IWICBitmapFrameDecode` implementation with lazy one-shot full-frame caching.
pub mod frame;
/// Fast out-of-process Windows Shell `IThumbnailProvider` for `.MOV` videos.
pub mod mov_thumb;
/// Safe `std::io::Read` + `std::io::Seek` adapter and RAII seek guard over COM `IStream`.
pub mod stream;
/// Fast out-of-process Windows Shell `IThumbnailProvider` for `.HEIC` / `.HEIF` images.
pub mod thumb;

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use heif_parser::HeifError;
use mf_decoder::DecodeError;
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_INVALIDARG, E_OUTOFMEMORY,
    E_POINTER, S_FALSE, S_OK, WINCODEC_ERR_BADIMAGE, WINCODEC_ERR_COMPONENTNOTFOUND,
    WINCODEC_ERR_UNSUPPORTEDOPERATION,
};
use windows::Win32::Graphics::Imaging::IWICBitmapDecoder;
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::UI::Shell::IThumbnailProvider;
use windows::core::{
    BOOL, Error as WinError, GUID, HRESULT, IUnknown, Interface, Ref, Result as WinResult,
    implement,
};

pub use bitmap::BgraBitmapSource;
pub use decoder::HeicWicDecoder;
pub use frame::HeicWicFrame;
pub use mov_thumb::MovThumbnailProvider;
pub use thumb::HeicThumbnailProvider;

/// Unique Terasyn COM Class ID (`{A3C7E814-92B5-4F61-8E3A-1D4C6B2F9071}`) for [`HeicWicDecoder`].
///
/// Registered under `HKLM\SOFTWARE\Classes\CLSID` and WIC's `BitmapDecoders` category
/// so Windows Photos and `IWICImagingFactory` can discover our HEIC codec.
pub const CLSID_HEIC_WIC: GUID = GUID::from_u128(0xA3C7_E814_92B5_4F61_8E3A_1D4C_6B2F_9071);

/// Braced Windows Registry string representation of [`CLSID_HEIC_WIC`].
pub const CLSID_HEIC_WIC_STR: &str = "{A3C7E814-92B5-4F61-8E3A-1D4C6B2F9071}";

/// Unique Terasyn COM Class ID (`{B4D8F925-03C6-4E72-9F4B-2E5D7C3A8182}`) for [`HeicThumbnailProvider`].
///
/// Registered as the `IThumbnailProvider` ShellEx handler for `.heic` and `.heif`
/// so File Explorer requests thumbnails directly through `dllhost.exe`.
pub const CLSID_HEIC_THUMB: GUID = GUID::from_u128(0xB4D8_F925_03C6_4E72_9F4B_2E5D_7C3A_8182);

/// Braced Windows Registry string representation of [`CLSID_HEIC_THUMB`].
pub const CLSID_HEIC_THUMB_STR: &str = "{B4D8F925-03C6-4E72-9F4B-2E5D7C3A8182}";

/// Unique Terasyn COM Class ID (`{C5E90A36-14D7-4F83-A05C-3F6E8D4B9293}`) for [`MovThumbnailProvider`].
///
/// Registered as the `IThumbnailProvider` ShellEx handler for `.mov` files
/// so File Explorer renders upright HEVC/H.264 QuickTime video thumbnails.
pub const CLSID_MOV_THUMB: GUID = GUID::from_u128(0xC5E9_0A36_14D7_4F83_A05C_3F6E_8D4B_9293);

/// Braced Windows Registry string representation of [`CLSID_MOV_THUMB`].
pub const CLSID_MOV_THUMB_STR: &str = "{C5E90A36-14D7-4F83-A05C-3F6E8D4B9293}";

/// Standard Microsoft WIC Container Format GUID for HEIF/HEIC (`{E1E62521-6787-405B-A339-500715B5763F}`).
///
/// Returned by `HeicWicDecoder::GetContainerFormat` so WIC callers recognize the
/// image container as standard HEIF rather than an unknown proprietary format.
pub const GUID_CONTAINER_FORMAT_HEIF: GUID =
    GUID::from_u128(0xE1E6_2521_6787_405B_A339_5007_15B5_763F);

/// Vendor string written to WIC codec registry metadata (`Author` / `Vendor`).
pub const VENDOR_NAME: &str = "Terasyn";

/// Target deployment path used by `scripts/install.ps1` and `scripts/uninstall.ps1`.
pub const DEFAULT_INSTALL_PATH: &str =
    r"C:\Program Files\TerasynMediaCodecs\iphone_media_ext.dll";

/// Process-wide count of live COM objects plus active `IClassFactory::LockServer` holds.
///
/// Checked by `DllCanUnloadNow` (similar to a Java `AtomicInteger` tracking active
/// native handles). Every COM object increments this on construction and decrements
/// it in its `Drop` implementation.
static OBJECT_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Increments the global active COM object / server-lock counter.
///
/// Called when constructing any COM object exposed by this DLL or when
/// `IClassFactory::LockServer(TRUE)` is invoked. Uses `Ordering::Relaxed` because
/// incrementing an already-loaded DLL's count does not publish data to another thread.
pub(crate) fn inc_object_count() {
    OBJECT_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Decrements the global active COM object / server-lock counter without underflow.
///
/// Called in every COM object's `Drop` destructor and on `IClassFactory::LockServer(FALSE)`.
/// Uses `Ordering::Release` so all teardown work happens-before `active_object_count`'s
/// `Ordering::Acquire` load in `DllCanUnloadNow`, and `saturating_sub(1)` guards against
/// mismatched `LockServer(FALSE)` calls from misbehaving COM hosts.
pub(crate) fn dec_object_count() {
    let _ = OBJECT_COUNT.try_update(Ordering::Release, Ordering::Relaxed, |n| {
        Some(n.saturating_sub(1))
    });
}

/// Returns the current number of live COM objects and active `LockServer` holds.
///
/// Used by [`can_unload_now`] (`DllCanUnloadNow`) and by leak-verification tests in
/// `cli-harness` to assert that every COM object has been cleanly released (`0`).
///
/// # Returns
/// Current atomic count with `Ordering::Acquire` synchronization.
#[must_use]
pub fn active_object_count() -> usize {
    OBJECT_COUNT.load(Ordering::Acquire)
}

/// Translates an internal [`DecodeError`] into a Win32/WIC `HRESULT` raw `i32` at the COM boundary.
///
/// COM interfaces cannot propagate Rust `Result` error enums directly to Windows callers;
/// every failure must map to a well-known `HRESULT` so File Explorer, Windows Photos, and
/// WIC arbitration react appropriately (e.g., skipping corrupt files without retrying).
///
/// # Arguments
/// - `err`: Borrowed reference to the [`DecodeError`] returned by `heif_parser` or `mf_decoder`.
///
/// # Returns
/// The signed 32-bit `HRESULT` bit pattern (`HRESULT.0`):
/// - `HeifError::Io` -> `E_FAIL`
/// - `HeifError::UnexpectedEof` / `HeifError::InvalidBox` -> `WINCODEC_ERR_BADIMAGE`
/// - `HeifError::UnsupportedFormat` / `DecodeError::Unsupported` -> `WINCODEC_ERR_UNSUPPORTEDOPERATION`
/// - `DecodeError::MediaFoundation` -> preserves the original Media Foundation `HRESULT` verbatim
/// - `DecodeError::DimensionsExceeded` -> `E_OUTOFMEMORY` (defends against decompression bombs)
/// - `DecodeError::InvalidBuffer` -> `E_INVALIDARG`
/// - `DecodeError::NoHevcMftFound` -> `WINCODEC_ERR_COMPONENTNOTFOUND`
#[must_use]
pub fn decode_error_to_hresult(err: &DecodeError) -> i32 {
    match err {
        DecodeError::Heif(HeifError::Io(_)) => E_FAIL.0,
        DecodeError::Heif(HeifError::UnexpectedEof { .. } | HeifError::InvalidBox { .. }) => {
            WINCODEC_ERR_BADIMAGE.0
        }
        DecodeError::Heif(HeifError::UnsupportedFormat(_)) | DecodeError::Unsupported(_) => {
            WINCODEC_ERR_UNSUPPORTEDOPERATION.0
        }
        DecodeError::MediaFoundation { hresult, .. } => *hresult,
        DecodeError::DimensionsExceeded { .. } => E_OUTOFMEMORY.0,
        DecodeError::InvalidBuffer(_) => E_INVALIDARG.0,
        DecodeError::NoHevcMftFound { .. } => WINCODEC_ERR_COMPONENTNOTFOUND.0,
    }
}

/// Discriminator selecting which COM class [`TerasynClassFactory`] instantiates.
#[derive(Clone, Copy)]
enum ClassKind {
    /// Instantiates [`HeicWicDecoder`] (`IWICBitmapDecoder`).
    HeicWicDecoder,
    /// Instantiates [`HeicThumbnailProvider`] (`IInitializeWithStream` + `IThumbnailProvider`).
    HeicThumbProvider,
    /// Instantiates [`MovThumbnailProvider`] (`IInitializeWithStream` + `IThumbnailProvider`).
    MovThumbProvider,
}

/// COM `IClassFactory` implementation that instantiates Terasyn's COM classes.
///
/// In COM, clients do not call constructors directly across DLL boundaries. Instead,
/// Windows calls `DllGetClassObject` to obtain an `IClassFactory` (analogous to a
/// Java `Supplier`/`Factory` interface) and then calls `CreateInstance` to construct
/// the actual decoder or thumbnail provider.
#[implement(IClassFactory)]
struct TerasynClassFactory {
    /// Which COM class this factory instance produces on `CreateInstance`.
    kind: ClassKind,
}

impl TerasynClassFactory {
    /// Creates a new factory for `kind` and increments the DLL's active COM object count.
    ///
    /// # Arguments
    /// - `kind`: Identifies whether this factory builds [`HeicWicDecoder`],
    ///   [`HeicThumbnailProvider`], or [`MovThumbnailProvider`].
    ///
    /// # Returns
    /// A new [`TerasynClassFactory`] ready to be converted `.into()` a COM `IClassFactory`.
    fn new(kind: ClassKind) -> Self {
        inc_object_count();
        Self { kind }
    }
}

impl Drop for TerasynClassFactory {
    /// Decrements the DLL's active COM object count when COM's final `Release()` frees this factory.
    fn drop(&mut self) {
        dec_object_count();
    }
}

// `windows-rs` defines `IClassFactory_Impl::CreateInstance` as a safe `fn` taking raw out-pointers.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
impl IClassFactory_Impl for TerasynClassFactory_Impl {
    /// Instantiates the COM class bound to this factory and queries it for the requested interface.
    ///
    /// Called by Windows (`CoCreateInstance`, WIC, or File Explorer's `dllhost.exe`) after
    /// obtaining this factory from `DllGetClassObject`.
    ///
    /// # Arguments
    /// - `punkouter`: Controlling `IUnknown` for COM aggregation. Must be `None` because
    ///   none of our classes support aggregation.
    /// - `riid`: Raw pointer to the requested interface IID (e.g., `IID_IWICBitmapDecoder`,
    ///   `IID_IInitializeWithStream`, or `IID_IThumbnailProvider`).
    /// - `ppvobject`: Out-pointer receiving the newly created COM interface pointer with an
    ///   owned reference count of 1. Always initialized to null before branching per COM rules.
    ///
    /// # Returns
    /// `Ok(())` (`S_OK`) when the object is created and implements `*riid`.
    ///
    /// # Errors
    /// - `E_POINTER`: `riid` or `ppvobject` is null.
    /// - `CLASS_E_NOAGGREGATION`: `punkouter` is `Some(_)`.
    /// - `E_NOINTERFACE`: The constructed object does not implement the requested `*riid`.
    fn CreateInstance(
        &self,
        punkouter: Ref<'_, IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> WinResult<()> {
        if riid.is_null() || ppvobject.is_null() {
            return Err(WinError::from(E_POINTER));
        }
        // SAFETY: Initialize out-pointer to null per COM rules before branching.
        unsafe {
            *ppvobject = std::ptr::null_mut();
        }
        if punkouter.is_some() {
            return Err(WinError::from(CLASS_E_NOAGGREGATION));
        }

        match self.kind {
            ClassKind::HeicWicDecoder => {
                let decoder: IWICBitmapDecoder = HeicWicDecoder::new().into();
                // SAFETY: `riid` and `ppvobject` were null-checked above; `query` transfers an owned ref.
                unsafe { decoder.query(riid, ppvobject).ok() }
            }
            ClassKind::HeicThumbProvider => {
                let provider: IThumbnailProvider = HeicThumbnailProvider::new().into();
                // SAFETY: `riid` and `ppvobject` were null-checked above; `query` transfers an owned ref.
                unsafe { provider.query(riid, ppvobject).ok() }
            }
            ClassKind::MovThumbProvider => {
                let provider: IThumbnailProvider = MovThumbnailProvider::new().into();
                // SAFETY: `riid` and `ppvobject` were null-checked above; `query` transfers an owned ref.
                unsafe { provider.query(riid, ppvobject).ok() }
            }
        }
    }

    /// Locks or unlocks this DLL in memory so COM does not unload it between object creations.
    ///
    /// Called by COM hosts that want to keep the server pinned even while zero object
    /// instances exist temporarily.
    ///
    /// # Arguments
    /// - `flock`: Non-zero (`TRUE`) to increment the lock count; zero (`FALSE`) to decrement it.
    ///
    /// # Returns
    /// Always returns `Ok(())` (`S_OK`).
    fn LockServer(&self, flock: BOOL) -> WinResult<()> {
        if flock.as_bool() {
            inc_object_count();
        } else {
            dec_object_count();
        }
        Ok(())
    }
}

/// Rust-callable implementation of the COM `DllGetClassObject` entry point.
///
/// Called both by the exported C ABI `DllGetClassObject` function and directly by
/// `cli-harness` for in-process testing without requiring registry installation.
///
/// # Arguments
/// - `rclsid`: Pointer to the COM Class ID (`CLSID`) being requested.
/// - `riid`: Pointer to the factory interface ID requested (typically `IClassFactory::IID`).
/// - `ppv`: Out-pointer receiving the newly created factory interface pointer (set to null first).
///
/// # Returns
/// - `S_OK` if `rclsid` is recognized and `*ppv` receives a valid interface pointer.
/// - `E_POINTER` if any pointer argument is null.
/// - `CLASS_E_CLASSNOTAVAILABLE` if `*rclsid` is not one of [`CLSID_HEIC_WIC`],
///   [`CLSID_HEIC_THUMB`], or [`CLSID_MOV_THUMB`].
/// - `E_NOINTERFACE` if the factory does not implement `*riid`.
///
/// # Safety
/// - When non-null, `rclsid` and `riid` must point to valid, aligned, readable `GUID` values.
/// - When non-null, `ppv` must point to a valid, aligned, writable `*mut c_void` slot.
/// - On `S_OK`, the caller receives one owned COM reference in `*ppv` and must eventually
///   call `IUnknown::Release` on it.
pub unsafe fn get_class_object(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: Initialize out-pointer to null per COM rules.
    unsafe {
        *ppv = std::ptr::null_mut();
    }

    // SAFETY: `rclsid` was null-checked above.
    let clsid = unsafe { *rclsid };
    let kind = if clsid == CLSID_HEIC_WIC {
        ClassKind::HeicWicDecoder
    } else if clsid == CLSID_HEIC_THUMB {
        ClassKind::HeicThumbProvider
    } else if clsid == CLSID_MOV_THUMB {
        ClassKind::MovThumbProvider
    } else {
        return CLASS_E_CLASSNOTAVAILABLE;
    };

    let factory: IClassFactory = TerasynClassFactory::new(kind).into();
    // SAFETY: `riid` and `ppv` were null-checked above; `query` calls `AddRef` on success.
    unsafe { factory.query(riid, ppv) }
}

/// Rust-callable implementation of the COM `DllCanUnloadNow` entry point.
///
/// COM periodically polls this function (e.g., via `CoFreeUnusedLibraries` in `dllhost.exe`)
/// to decide whether it is safe to call `FreeLibrary` on `iphone_media_ext.dll`.
///
/// # Returns
/// - `S_OK` when [`active_object_count`] is `0` (safe to unload the DLL).
/// - `S_FALSE` when one or more COM objects or `LockServer` holds are still alive.
pub fn can_unload_now() -> HRESULT {
    if active_object_count() == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

// Exported strictly as `PRIVATE` via `exports.def` (avoids MSVC LNK4104).

/// Standard COM DLL entry point called by Windows (`CoGetClassObject` / `CoCreateInstance`).
///
/// Exported with an unmangled C symbol (`#[unsafe(no_mangle)]`) using the Windows
/// `extern "system"` calling convention and marked `PRIVATE` in `exports.def` so import
/// libraries never re-export it.
///
/// # Arguments
/// - `rclsid`: Pointer to the requested COM Class ID (`GUID`).
/// - `riid`: Pointer to the requested class-factory interface ID (`GUID`).
/// - `ppv`: Out-pointer receiving the interface pointer on success.
///
/// # Returns
/// Standard COM `HRESULT` forwarded from [`get_class_object`] (`S_OK`, `E_POINTER`,
/// `CLASS_E_CLASSNOTAVAILABLE`, or `E_NOINTERFACE`).
///
/// # Safety
/// Must obey the Win32 `DllGetClassObject` ABI contract: all non-null pointer arguments
/// must be valid, properly aligned, and live for the duration of the call.
#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: Forwards COM `DllGetClassObject` contract directly to `get_class_object`.
    unsafe { get_class_object(rclsid, riid, ppv) }
}

/// Standard COM DLL entry point polled by Windows to determine whether this DLL can be unloaded.
///
/// Exported with `#[unsafe(no_mangle)]` and `extern "system"` as `PRIVATE` via `exports.def`.
///
/// # Returns
/// `S_OK` if zero COM objects and server locks remain active; otherwise `S_FALSE`.
#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    can_unload_now()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_truncated_heif_to_bad_image() {
        let err = DecodeError::from(HeifError::UnexpectedEof { offset: 512 });
        assert_eq!(decode_error_to_hresult(&err), WINCODEC_ERR_BADIMAGE.0);
    }

    #[test]
    fn maps_oversized_dimensions_to_out_of_memory() {
        let err = DecodeError::DimensionsExceeded {
            width: 20_000,
            height: 20_000,
            max_edge: mf_decoder::MAX_IMAGE_EDGE,
        };
        assert_eq!(decode_error_to_hresult(&err), E_OUTOFMEMORY.0);
    }

    #[test]
    fn preserves_media_foundation_hresult() {
        let mf_err = 0xC00D_36B4_u32 as i32;
        let err = DecodeError::MediaFoundation {
            hresult: mf_err,
            context: "ProcessOutput",
        };
        assert_eq!(decode_error_to_hresult(&err), mf_err);
    }

    #[test]
    fn dll_can_unload_tracks_decoder_lifetime() {
        assert_eq!(can_unload_now(), S_OK);
        {
            let decoder: IWICBitmapDecoder = HeicWicDecoder::new().into();
            assert_eq!(can_unload_now(), S_FALSE);
            assert!(active_object_count() >= 1);
            drop(decoder);
        }
        assert_eq!(can_unload_now(), S_OK);
    }
}
