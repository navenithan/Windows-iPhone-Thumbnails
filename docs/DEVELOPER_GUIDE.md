# Developer & Rust Learning Guide — `Windows-iPhone-Thumbnails`

Welcome! This guide is written specifically for developers coming from **Java (or C#)** who are learning **Rust** and Windows systems programming, and want a clear starting point for reading and modifying this codebase.

---

## 1. How Hover Documentation Works in Rust (`rustdoc` = Rust's JavaDoc)

In Java, you write `/** ... @param ... @return ... @throws ... */` above methods so your IDE displays rich tooltips on mouse hover and `javadoc` generates HTML docs.

Rust has the **exact same built-in system**, called **`rustdoc`**, using **Markdown**:
- **`///`** (triple slash) documents the function, struct, enum, or field directly below it.
- **`//!`** (slash-slash-bang) documents the entire file/module or crate at the top of the file.
- Standard sections we use on every public function:
  - `# Arguments` (equivalent to Java's `@param`)
  - `# Returns` (equivalent to Java's `@return`)
  - `# Errors` (equivalent to Java's `@throws`)
  - `# Safety` (documents preconditions on `unsafe fn`)

### How to View Interactive Documentation
1. **Hover in your IDE:** Open this repo in VS Code / Antigravity / RustRover with the **`rust-analyzer`** extension installed. Hover your mouse over any function, struct, or parameter — the full `///` documentation, argument types, and return type appear immediately.
2. **Generate a full local HTML documentation site (like Javadoc HTML):**
   ```powershell
   cargo doc --workspace --no-deps --open
   ```
   This builds searchable HTML pages for all 4 crates (`heif_parser`, `mf_decoder`, `iphone_media_ext`, `cli_harness`) and opens them in your browser!

---

## 2. Java-to-Rust Cheat Sheet (Patterns Used in This Repo)

| Java Concept | Rust Equivalent Used Here | Where to See It |
| :--- | :--- | :--- |
| `class` + fields + methods | `pub struct` + `impl MyStruct { ... }` | `heif-parser/src/items.rs` |
| `interface` + `implements` | `pub trait` + `impl Trait for Struct` | `Read + Seek` in `shell-ext/src/stream.rs` |
| Checked exceptions (`throws IOException`) | `Result<T, E>` + `?` early-return operator | Every `fn ... -> Result<...>` |
| `null` / `Optional<T>` | `Option<T>` (`Some(val)` / `None`) | `thumbnail_item_id: Option<u32>` |
| `try-with-resources` (`AutoCloseable`) | **RAII (`impl Drop`)** — runs automatically when a variable leaves scope | `MfSession`, `ComGuard`, `StreamPosGuard`, `ReadNv12Lock` |
| `synchronized` / `ReentrantLock` | `Mutex<T>` (wraps the *data* itself so you cannot forget to lock!) | `HeicWicDecoder`, `HeicThumbnailProvider` |
| Thread-safe shared reference (`final` ref) | `Arc<T>` (Atomic Reference Counting — zero GC pause!) | `Arc<ParsedHeic>` shared between `HeicWicDecoder` & `HeicWicFrame` |
| Lazy one-time thread-safe cache | `OnceLock<T>` (`get_or_init`) | `HeicWicFrame::decoded` (decodes 48 tiles once, serves 49 strip reads in 7ms) |
| `ExecutorService` parallel tasks | `std::thread::scope` (borrows stack data safely with zero `'static` leaks) | Parallel tile decode in `mf-decoder/src/stitch.rs` |
| JNI / native boundary | `unsafe { ... }` with mandatory `// SAFETY:` comments | `mf-decoder/src/mft.rs`, `shell-ext/src/dib.rs` |

---

## 3. Where to Start Reading the Code (Guided 5-Step Reading Order)

Do **not** start with COM or Media Foundation! Follow this bottom-up order from easiest pure Rust to Windows integration:

### Step 1 — Start Here: Pure-Rust Container Parser (`heif-parser`)
*Zero `unsafe`, zero Windows APIs, zero external dependencies.*
1. [`heif-parser/src/error.rs`](../heif-parser/src/error.rs) — Learn how Rust enums represent typed errors cleanly (`HeifError`).
2. [`heif-parser/src/boxes.rs`](../heif-parser/src/boxes.rs) — Streaming ISO-BMFF binary box reader (`FourCC`, `BoxHeader`, checked arithmetic, recursion limits).
3. [`heif-parser/src/items.rs`](../heif-parser/src/items.rs) — Parses `ftyp`, `pitm`, `iinf`/`infe`, `iref` (`dimg` tile list + `thmb`), `iloc` byte ranges, and `grid` layout.
4. [`heif-parser/src/props.rs`](../heif-parser/src/props.rs) — Parses `ipco`/`ipma` properties (`ispe` size, `irot` rotation, `imir` mirror, `hvcC` VPS/SPS/PPS).
5. [`heif-parser/src/annexb.rs`](../heif-parser/src/annexb.rs) — Two-pass bounds-checked length-prefixed NALU → Annex-B (`00 00 00 01`) converter.

### Step 2 — Pixel Math & Media Foundation Decoding (`mf-decoder`)
*Pure-Rust pixel transforms + Windows Media Foundation (`IMFTransform` / `IMFSourceReader`).*
1. [`mf-decoder/src/lib.rs`](../mf-decoder/src/lib.rs) — `BgraImage` (bounds-validated pixel buffer) and `DecodeError`.
2. [`mf-decoder/src/color.rs`](../mf-decoder/src/color.rs) — Pure-Rust Q8 fixed-point NV12→BGRA, 32×32 cache-blocked rotation, bilinear `scale_to_fit`, and direct NV12→256px HDR-tonemapped downscaler.
3. [`mf-decoder/src/mft.rs`](../mf-decoder/src/mft.rs) — RAII `ComGuard` + `MfSession` + `HevcMft` activation via `MFTEnumEx`.
4. [`mf-decoder/src/decode.rs`](../mf-decoder/src/decode.rs) — Single-frame `ProcessInput` → `COMMAND_DRAIN` → `ProcessOutput` loop + `decode_heic_thumbnail`.
5. [`mf-decoder/src/stitch.rs`](../mf-decoder/src/stitch.rs) — Multicore `std::thread::scope` parallel tile decode & clipped canvas blitting.
6. [`mf-decoder/src/mov.rs`](../mf-decoder/src/mov.rs) — `.MOV` metadata inspection (`IMFSourceReader`) + fast 1-keyframe `.MOV` thumbnail extractor.

### Step 3 — Thin Windows COM / WIC / Shell Adapter (`shell-ext` → `iphone_media_ext.dll`)
1. [`shell-ext/src/stream.rs`](../shell-ext/src/stream.rs) — Safe `IStream` → `Read + Seek` adapter + RAII `StreamPosGuard`.
2. [`shell-ext/src/dib.rs`](../shell-ext/src/dib.rs) — Top-down 32bpp `CreateDIBSection` (`HBITMAP`) builder for Explorer thumbnails.
3. [`shell-ext/src/bitmap.rs`](../shell-ext/src/bitmap.rs) — Bounds-checked `copy_bgra_pixels` + `BgraBitmapSource` (`IWICBitmapSource`).
4. [`shell-ext/src/thumb.rs`](../shell-ext/src/thumb.rs) — `HeicThumbnailProvider` (`IInitializeWithStream` + `IThumbnailProvider`, JPEG-speed `.HEIC` thumbnails).
5. [`shell-ext/src/mov_thumb.rs`](../shell-ext/src/mov_thumb.rs) — `MovThumbnailProvider` (fast upright `.MOV` thumbnails).
6. [`shell-ext/src/decoder.rs`](../shell-ext/src/decoder.rs) & [`shell-ext/src/frame.rs`](../shell-ext/src/frame.rs) — `HeicWicDecoder` + `HeicWicFrame` (full-resolution Windows Photos / Paint WIC support).
7. [`shell-ext/src/lib.rs`](../shell-ext/src/lib.rs) & [`shell-ext/exports.def`](../shell-ext/exports.def) — `DllGetClassObject` (dispatching all 3 CLSIDs), atomic `OBJECT_COUNT`, and `DllCanUnloadNow`.

### Step 4 — Local Testing Without Touching Explorer (`cli-harness`)
- [`cli-harness/src/main.rs`](../cli-harness/src/main.rs) — Run any stage directly in the terminal (`dump-heic`, `inspect-heic`, `dump-annexb`, `probe-mft`, `heic-thumb`, `heic-full`, `wic-test`, `wic-discover`, `thumb-provider`, `inspect-mov`, `mov-thumb`, `mov-provider`, `harden-test`).

### Step 5 — Architecture Diagrams
- Explore all **14 UML 2.5 diagrams** in [`docs/uml/README.md`](./uml/README.md).

---

## 4. Safety & Quality Rules Enforced in This Repo

- **Zero `unsafe` in `heif-parser`:** `#![forbid(unsafe_code)]` makes the compiler reject any `unsafe` block inside the container parser.
- **Zero Panics in Library Crates:** Non-test builds enforce `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]`, and `[profile.release]` sets `panic = "abort"` so a panic can never unwind across a Windows COM FFI boundary into `explorer.exe`.
- **100% Audited `unsafe`:** Workspace sets `unsafe_op_in_unsafe_fn = "deny"` and requires an explicit `// SAFETY:` comment explaining every `unsafe` block.
- **DoS Guards:** Hard `MAX_IMAGE_EDGE = 16_384`, `MAX_BOX_DEPTH = 32`, `MAX_BOX_COUNT = 65_536`, and `MAX_COMPRESSED_SAMPLE_BYTES = 32 MiB` prevent crafted files from causing OOM crashes in File Explorer.
