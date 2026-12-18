# Interaction UML Diagrams (11–14) — `Windows-iPhone-Thumbnails`

Interaction diagrams show **how objects collaborate over time**: the exact order of calls, numbered message links, decision-framed sub-interactions, and real measured millisecond budgets.

---

## 11. Sequence Diagram

Traces the three main real-world Windows user flows: **(A) Fast `.HEIC` Thumbnail**, **(B) Full-Res `.HEIC` in Windows Photos**, and **(C) Fast `.MOV` Thumbnail**.

```mermaid
sequenceDiagram
    autonumber
    actor User as Windows User
    participant Exp as File Explorer / Photos
    participant Surr as dllhost.exe / WIC
    participant Ext as iphone_media_ext.dll
    participant Pars as heif-parser (Pure Rust)
    participant MF as mf-decoder (Media Foundation)
    participant MFT as HEVC MFT (Terasyn / OS)

    rect rgb(235, 245, 255)
        Note over User,MFT: Flow A — Fast .HEIC Thumbnail (Explorer Large/XL Icons)
        User->>Exp: Opens iPhone Photos folder
        Exp->>Surr: Bind .heic ShellEx {e357fccd-...} -> CLSID_HEIC_THUMB
        Surr->>Ext: IInitializeWithStream::Initialize(IStream)
        Surr->>Ext: IThumbnailProvider::GetThumbnail(cx=256)
        Ext->>Pars: parse_heic(BufReader<IStreamReader>)
        Pars-->>Ext: ParsedHeic (thmb id=37, 320x240, irot=270° CCW)
        Ext->>MF: decode_heic_thumbnail_from_parsed()
        MF->>Pars: extract_thumbnail_annex_b() -> 17.5 KB
        MF->>MFT: ProcessInput + COMMAND_DRAIN + ProcessOutput
        MFT-->>MF: NV12 frame (320x240)
        MF-->>Ext: Upright BGRA (240x320) -> scale_to_fit -> 192x256
        Ext-->>Surr: Top-down 32bpp HBITMAP + WTSAT_RGB
        Surr-->>Exp: Display crisp thumbnail (~10-15ms warm)
    end

    rect rgb(240, 252, 240)
        Note over User,MFT: Flow B — Full-Resolution .HEIC in Windows Photos (WIC)
        User->>Exp: Double-clicks IMG_0001.HEIC
        Exp->>Surr: IWICImagingFactory::CreateDecoderFromFilename()
        Surr->>Ext: QueryCapability(IStream)
        Ext->>Pars: probe headers (StreamPosGuard restores offset 0)
        Ext-->>Surr: 0x13 (SameEncoder | CanDecodeAllImages | CanDecodeThumbnail)
        Surr->>Ext: Initialize(IStream) -> GetFrame(0) -> CopyPixels()
        Ext->>MF: decode_heic_full_from_parsed() (8-thread parallel tile decode)
        loop 35..48 tiles across worker pool
            MF->>MFT: ProcessInput(tile) + DRAIN + ProcessOutput + FLUSH
            MFT-->>MF: NV12 512x512 tile
        end
        MF-->>Ext: Stitched, cropped, rotated BGRA (2320x3088 / 3024x4032)
        Ext-->>Surr: Cached in OnceLock -> copy strips to Photos
    end

    rect rgb(255, 246, 235)
        Note over User,MFT: Flow C — Fast .MOV Thumbnail (Explorer)
        Exp->>Surr: Bind .mov ShellEx -> CLSID_MOV_THUMB
        Surr->>Ext: Initialize(IStream) -> GetThumbnail(cx=256)
        Ext->>MF: decode_mov_thumbnail_stream(IStream, 256)
        MF->>MFT: Decode 1 CleanPoint IDR keyframe -> direct NV12->256px BGRA + rotation
        MFT-->>MF: NV12 (1920x1080)
        MF-->>Ext: Upright BGRA (256x144 or 144x256)
        Ext-->>Surr: Top-down 32bpp HBITMAP + WTSAT_RGB
    end
```

---

## 12. Communication Diagram

Shows the **structural object links labeled with numbered messages** for a `.HEIC` thumbnail extraction inside `dllhost.exe` (same collaboration as Flow A, emphasizing object topology over vertical time).

```mermaid
flowchart LR
    H["host : dllhost.exe"]
    P["provider : HeicThumbnailProvider"]
    S["stream : ComStream\n(BufReader 32 KiB)"]
    HP["parser : heif-parser"]
    MD["pipeline : mf-decoder"]
    MFT["decoder : HevcMft"]
    COL["color : Color + Scale"]
    DIB["gdi : create_top_down_dib"]

    H -- "1: Initialize(IStream)\n2: GetThumbnail(256)" --> P
    P -- "3: seek(0)" --> S
    P -- "4: parse_heic(&mut reader)" --> HP
    HP -- "4.1: read ISO-BMFF boxes" --> S
    P -- "5: decode_heic_thumbnail_from_parsed()" --> MD
    MD -- "5.1: extract_thumbnail_annex_b()" --> HP
    MD -- "5.2: decode_annex_b(bytes)" --> MFT
    MD -- "5.3: nv12_to_bgra + crop + irot" --> COL
    P -- "6: scale_to_fit(256)" --> COL
    P -- "7: create_top_down_dib(&scaled)" --> DIB
    DIB -- "8: HBITMAP (32bpp)" --> P
    P -- "9: S_OK + HBITMAP + WTSAT_RGB" --> H
```

---

## 13. Interaction Overview Diagram

Combines **activity control flow** with **referenced UML interaction frames (`sd ...`)** so you can see the entire extension's runtime dispatch at a glance.

```mermaid
flowchart TD
    START(("Start:\nCOM Activation")) --> DISP["sd DllGetClassObject\nDispatch CLSID -> TerasynClassFactory"]
    DISP --> BR{"Requested\nCLSID?"}

    BR -- "CLSID_HEIC_WIC\n{A3C7E814-...}" --> SD_Q["sd QueryCapability\nPeek ftyp/meta & restore seek pos"]
    SD_Q --> SD_WI["sd WicInitialize\nParse Arc<ParsedHeic>"]
    SD_WI --> W_OPT{"Host requests\nthumbnail or full?"}
    W_OPT -- "GetThumbnail" --> SD_TH["sd DecodeHeicThmb\n1 HEVC frame -> BgraBitmapSource"]
    W_OPT -- "GetFrame(0)->CopyPixels" --> SD_FULL["sd StitchHeicGrid\n8-worker parallel tiles -> OnceLock"]
    SD_TH --> SD_UNLOAD
    SD_FULL --> SD_UNLOAD

    BR -- "CLSID_HEIC_THUMB\n{B4D8F925-...}" --> SD_HT["sd HeicThumbProvider\nBufReader -> thmb (or grid) -> scale -> HBITMAP"]
    SD_HT --> SD_UNLOAD

    BR -- "CLSID_MOV_THUMB\n{C5E90A36-...}" --> SD_MT["sd MovThumbProvider\nIStream -> 1 IDR keyframe -> direct NV12 scale\n+ CW rotation -> HBITMAP"]
    SD_MT --> SD_UNLOAD

    SD_UNLOAD["sd DllCanUnloadNow\nDrop COM refs -> OBJECT_COUNT == 0 -> S_OK"] --> DONE(("End"))
```

---

## 14. Timing Diagram

Visualizes **real measured release-mode execution timelines** on an Intel Core Ultra 5 235U (software `Terasyn-HEVC-MFT`), comparing why `HeicThumbnailProvider` matches JPEG speed while `HeicWicDecoder` renders full 12MP photos cleanly.

```mermaid
flowchart TB
    subgraph T1["Timeline 1: HeicThumbnailProvider (Warm dllhost.exe — ~15 ms total, JPEG-speed)"]
        direction LR
        A1["0-2 ms\nParse ftyp/meta\n(BufReader)"] --> A2["2-12 ms\nDecode 1 thmb frame\n(320x240 HEVC)"] --> A3["12-13 ms\nNV12->BGRA + irot\n+ scale to 192x256"] --> A4["13-15 ms\nCreateDIBSection\nHBITMAP -> Explorer"]
    end

    subgraph T2["Timeline 2: HeicWicDecoder Full-Res 12MP (landscape.heic, 48 tiles — 207.9 ms total)"]
        direction LR
        B1["0-3 ms\nParse 48-tile grid\n& extract Annex-B"] --> B2["3-185 ms\n8 parallel workers\ndecode 48 x 512x512 tiles\n+ Q8 NV12->BGRA blit"] --> B3["185-208 ms\n32x32 cache-tiled\nirot 270° CCW\n(3024x4032 = 48.7 MB)"] --> B4["+7 ms\nSubsequent 64px strip\nCopyPixels (OnceLock hit)"]
    end

    subgraph T3["Timeline 3: MovThumbnailProvider (sample_sdr.mov 1080p portrait — ~76 ms cold / ~30 ms warm)"]
        direction LR
        C1["0-15 ms\nIMFSourceReader open\n& read CleanPoint IDR #0"] --> C2["15-74 ms\nDecode 1 1080p IDR frame\nvia multithreaded MFT"] --> C3["74-75 ms\nDirect NV12 -> 256px BGRA\n(<0.5 ms) + 90° CW rotate"] --> C4["75-76 ms\nCreateDIBSection\nHBITMAP 144x256"]
    end
```

### Measured Release Benchmarks Summary
| Pipeline | Test Asset | Resolution | Measured Time (Release) |
| :--- | :--- | :--- | :--- |
| `HeicThumbnailProvider` (`thumb-provider`) | `portrait.heic` / `landscape.heic` | `192×256` HBITMAP | `43.9–52.1 ms` cold CLI (`~10–15 ms` warm in `dllhost.exe`) |
| `HeicWicDecoder` full stitch (`heic-full`) | `portrait.heic` (35 tiles) | `2320×3088` (7.1 MP) | **`154.78 ms`** (6.6× faster than initial single-threaded build) |
| `HeicWicDecoder` full stitch (`heic-full`) | `landscape.heic` (48 tiles) | `3024×4032` (12.2 MP) | **`207.94 ms`** (7.2× faster than initial single-threaded build) |
| `HeicWicFrame` strip read (`wic-test`) | `portrait.heic` (49 × 64px strips) | `2320×3088` | **`6.97 ms`** (`OnceLock` cache hit, 100% byte-identical) |
| `MovThumbnailProvider` (`mov-provider`) | `sample_sdr.mov` (30fps, 90° CW) | `144×256` HBITMAP | **`75.99 ms`** cold CLI |
| `MovThumbnailProvider` (`mov-provider`) | `sample_hdr.mov` (60fps, 15.97s) | `256×144` HBITMAP | **`113.26 ms`** cold CLI |
