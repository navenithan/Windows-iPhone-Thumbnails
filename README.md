# Windows-iPhone-Thumbnails

A fast, zero-trust, auditable 64-bit native Windows media extension written in **pure Rust** (`windows-rs`, Rust Edition 2024) that enables **JPEG-speed File Explorer thumbnails** and **native Windows Photos / Paint viewing** for iPhone **`.HEIC` / `.HEIF`** photos and **`.MOV`** videos — with **zero bundled C/C++ codec libraries**.

> **Source-Only Public Release (`v0.1.0`):** This repository publishes **source code only** (no pre-compiled `.dll` or `.exe` binaries). Build locally from source with Cargo using the step-by-step instructions below.

---

## Why This Project Exists

On many Windows 10/11 PCs (especially commercial/enterprise laptops and clean Windows installs without paid Microsoft Store codec packs), copying photos and videos from an iPhone results in:
- Blank generic icons for `.HEIC` photos in File Explorer
- Missing, sideways, or slow/washed-out thumbnails for `.MOV` videos
- Inability to open `.HEIC` photos in Windows Photos or Paint

**`Windows-iPhone-Thumbnails`** solves this cleanly using **Approach A (OS-Native Media Foundation Delegation)**:
1. **Zero-`unsafe` Pure-Rust HEIF Parser (`heif-parser`):** Safely parses ISO-BMFF boxes, 35–48 tile grids (`dimg`), embedded thumbnails (`thmb`), orientation (`irot`/`imir`), and `hvcC` Annex-B streams with strict DoS bounds.
2. **OS-Native HEVC Delegation (`mf-decoder`):** Never ships or implements an HEVC codec itself — it delegates HEVC decoding to whatever **Windows Media Foundation HEVC MFT** is already registered on your PC (OEM hardware HEVC, Microsoft's HEVC Video Extensions, or a separate local personal MFT such as [`Terasyn-HEVC-MFT`](https://github.com/navenithan/Terasyn-HEVC-MFT)).
3. **Single Unified Native DLL (`iphone_media_ext.dll`):** Exports three COM classes from one tiny ~268 KiB DLL:
   - **`HeicThumbnailProvider`** (`IInitializeWithStream` + `IThumbnailProvider`) — Decodes the embedded `240×320` `thmb` item (`~10–15 ms` warm) so Explorer `.HEIC` scrolling matches JPEG speed!
   - **`HeicWicDecoder` + `HeicWicFrame`** (`IWICBitmapDecoder` + `IWICBitmapFrameDecode`) — Full-resolution multicore parallel tile stitching (`~155–208 ms` for 7–12 MP) with `OnceLock` caching for Windows Photos, Paint, and any WIC-aware app.
   - **`MovThumbnailProvider`** (`IInitializeWithStream` + `IThumbnailProvider`) — Single-keyframe upright `.MOV` thumbnails with direct NV12→256px downscaling, clockwise `MF_MT_VIDEO_ROTATION`, HLG/PQ HDR tone-mapping, and H.264 hardware fallback.

---

## Architecture, Learning Docs & All 14 UML 2.5 Diagrams

This project was also built as a structured **Rust learning codebase** with full hoverable JavaDoc-style Rustdoc (`///`) comments across every crate:

- **Developer & Rust Learning Guide (Java → Rust reading order):** [`docs/DEVELOPER_GUIDE.md`](./docs/DEVELOPER_GUIDE.md)
- **All 14 Standard UML 2.5 Diagrams (GitHub Mermaid):** [`docs/uml/README.md`](./docs/uml/README.md)
  - [7 Structural Diagrams](./docs/uml/01_structural_diagrams.md) *(Class, Composite Structure, Object, Component, Deployment, Package, Profile)*
  - [3 Behavioral Diagrams](./docs/uml/02_behavioral_diagrams.md) *(Use Case, Activity, State Machine)*
  - [4 Interaction Diagrams](./docs/uml/03_interaction_diagrams.md) *(Sequence, Communication, Interaction Overview, Timing)*
- **Interactive HTML API Docs (Rustdoc):** Run `cargo doc --workspace --no-deps --open` after cloning!

### 4-Crate Workspace Structure

| Crate | Purpose | Safety Boundary |
| :--- | :--- | :--- |
| [`heif-parser`](./heif-parser) | Pure-Rust ISO-BMFF / HEIF container parser & Annex-B converter | `#![forbid(unsafe_code)]`, **0 external deps**, panic-free |
| [`mf-decoder`](./mf-decoder) | Media Foundation MFT/SourceReader bridge, Q8 NV12→BGRA, 8-thread tile stitcher, `.MOV` extractor | Media Foundation + COM only (zero Shell/WIC), panic-free |
| [`shell-ext`](./shell-ext) | Thin COM/WIC/Shell adapter producing `iphone_media_ext.dll` | AppContainer-safe (`IStream` only, `DisableProcessIsolation = 0`), panic-free |
| [`cli-harness`](./cli-harness) | Local terminal test & benchmark runner (zero Explorer restarts needed while developing) | Dev/test binary only |

---

## Prerequisites (Build From Source on Windows x64)

1. **Windows 10 / 11 (64-bit x64)**
2. **Rust Toolchain (`x86_64-pc-windows-msvc`, Rust 1.85+ / Edition 2024):**
   ```powershell
   winget install Rustlang.Rustup
   ```
3. **Visual Studio 2022 / 2026 Build Tools** with the **"Desktop development with C++"** workload (provides `link.exe` and Windows 10/11 SDK).
4. **A Registered Windows Media Foundation HEVC Decoder MFT:**
   - Most consumer Intel / AMD / NVIDIA PCs include one from the OEM or Microsoft Store.
   - Verify with `cargo run -p cli-harness -- probe-mft`.
   - If your PC reports `0` registered HEVC MFTs (e.g., commercial laptop without OEM HEVC), you can build and install [`Terasyn-HEVC-MFT`](https://github.com/navenithan/Terasyn-HEVC-MFT) locally from source for personal use.

---

## Quick Start: Clone, Build, Test & Install

### 1. Clone the Repository
```powershell
git clone https://github.com/navenithan/Windows-iPhone-Thumbnails.git
cd Windows-iPhone-Thumbnails
```

### 2. Build & Run Unit Tests + Strict Lints
```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release -p shell-ext -p cli-harness
```
This builds `target\release\iphone_media_ext.dll` (~268 KiB) and `target\release\cli-harness.exe`.

### 3. Verify Locally With Your Own iPhone Files (Optional)
Drop any personal iPhone `.HEIC` / `.MOV` samples into `test_assets/` (gitignored — see [`test_assets/README.md`](./test_assets/README.md)), then test in-process before installing:
```powershell
.\target\release\cli-harness.exe probe-mft
.\target\release\cli-harness.exe inspect-heic test_assets/portrait.heic
.\target\release\cli-harness.exe thumb-provider test_assets/portrait.heic 256
.\target\release\cli-harness.exe mov-provider test_assets/sample.mov 256
.\target\release\cli-harness.exe harden-test
```

### 4. Install & Register on Windows (Administrator PowerShell)
> **Important:** Never register a DLL directly out of `target\release\` — Windows AppContainer apps (`Photos.exe`, `dllhost.exe`) cannot load DLLs from user profile directories. Always use `scripts\install.ps1`.

Run in an **elevated (Administrator) PowerShell**:
```powershell
.\scripts\install.ps1 -FlushThumbCache
```
What `install.ps1` does (100% plain-text and auditable):
1. Copies `target\release\iphone_media_ext.dll` → `C:\Program Files\TerasynMediaCodecs\iphone_media_ext.dll`.
2. Grants `ALL APPLICATION PACKAGES (*S-1-15-2-1)` Read & Execute (`RX`) ACL so AppContainer processes (`Photos.exe`, `dllhost.exe`) can load it.
3. Imports [`scripts/terasyn_heic_wic.reg`](./scripts/terasyn_heic_wic.reg) registering `CLSID_HEIC_WIC`, `CLSID_HEIC_THUMB`, and `CLSID_MOV_THUMB`.
4. With `-FlushThumbCache`, clears stale cached blank `thumbcache_*.db` files and restarts `explorer.exe`.

### 5. Uninstall Cleanly Anytime (Administrator PowerShell)
```powershell
.\scripts\uninstall.ps1
```
Restores Windows' default Photo (`{C7657C4A-...}`) and Video (`{9DBD2C50-...}`) thumbnail providers, deletes all Terasyn CLSID registry keys, and removes `iphone_media_ext.dll`.

---

## Source-Only Distribution & Licensing

- **Code License:** Dual-licensed under **[MIT](./LICENSE-MIT)** OR **[Apache-2.0](./LICENSE-APACHE)**, at your option.
- **Why No Pre-Compiled Binaries Are Uploaded:** Releases are published as **source-only tags** (`v0.1.0`) so users audit and compile locally with full zero-trust transparency and without third-party binary redistribution concerns.
- **No Bundled HEVC Decoder:** This repository contains **zero HEVC decoding algorithms** — it relies strictly on the user's existing Windows Media Foundation HEVC decoder.
- **Out of Scope:** `.AAE` files are Apple XML/Core Image edit sidecars containing no image pixels and are intentionally untouched.
