# Behavioral UML Diagrams (8–10) — `Windows-iPhone-Thumbnails`

Behavioral diagrams show **what the system does**: who uses it, what step-by-step decisions and parallel pipelines execute, and how stateful objects transition through their lifecycles.

---

## 8. Use Case Diagram

Shows every external actor interacting with `Windows-iPhone-Thumbnails` and the use cases served by our unified `iphone_media_ext.dll` and local `cli-harness`.

```mermaid
flowchart LR
    A_USER(("Actor:\nWindows User"))
    A_EXP(("Actor:\nFile Explorer"))
    A_PHO(("Actor:\nWindows Photos\n/ Paint"))
    A_DEV(("Actor:\nDeveloper /\nRust Learner"))

    subgraph SYS["System Boundary: Windows-iPhone-Thumbnails"]
        UC1(["UC-1: Browse fast .HEIC thumbnails\nin File Explorer"])
        UC2(["UC-2: Browse fast upright .MOV\nthumbnails in File Explorer"])
        UC3(["UC-3: Open full-resolution .HEIC\nin Windows Photos / Paint"])
        UC4(["UC-4: Export / convert .HEIC via\nWIC PNG encoder"])
        UC5(["UC-5: Inspect ISO-BMFF boxes,\nitems, hvcC & Annex-B NALUs"])
        UC6(["UC-6: Inspect .MOV codec, rotation,\nHDR metadata & keyframes"])
        UC7(["UC-7: Run hardening & COM leak\nverification suite"])
        UC8(["UC-8: Install / Uninstall DLL &\nflush Explorer thumbnail cache"])
    end

    A_USER --> UC1
    A_USER --> UC2
    A_USER --> UC3
    A_USER --> UC8
    A_EXP --> UC1
    A_EXP --> UC2
    A_PHO --> UC3
    A_PHO --> UC4
    A_DEV --> UC5
    A_DEV --> UC6
    A_DEV --> UC7
    A_DEV --> UC8
```

---

## 9. Activity Diagram

Shows the **complete end-to-end execution flow** for both `.HEIC` (fast thumbnail vs multicore full-grid stitching) and `.MOV` (single-keyframe fast HEVC path vs H.264 RGB32 fallback, with black-frame retry).

```mermaid
flowchart TD
    START(("Start:\nCOM IStream received")) --> EXT{"Which provider\nwas invoked?"}

    %% HEIC Fast Thumbnail Path
    EXT -- "HeicThumbnailProvider\n(Explorer .HEIC)" --> H_PARSE["Parse ISO-BMFF headers\nvia BufReader<IStreamReader>"]
    H_PARSE --> H_HAS_THMB{"Embedded 'thmb'\nitem exists?"}
    H_HAS_THMB -- "Yes (~10-15ms)" --> H_DEC_TH["Extract thmb Annex-B\nDecode 1 HEVC frame via MFT\nNV12 -> BGRA + crop + irot/imir"]
    H_HAS_THMB -- "No (fallback)" --> H_GRID_FORK
    H_DEC_TH --> H_SCALE["Bilinear scale_to_fit(cx)"]
    H_SCALE --> H_DIB["Create top-down 32bpp HBITMAP\nReturn WTSAT_RGB"]
    H_DIB --> END_OK(("End: S_OK"))

    %% HEIC Full-Res WIC Path
    EXT -- "HeicWicDecoder / Frame\n(Windows Photos)" --> W_INIT["Initialize: parse_heic()\ninto Arc<ParsedHeic>"]
    W_INIT --> W_CALL{"CopyPixels()\ncalled?"}
    W_CALL -- "OnceLock cached" --> W_COPY["copy_bgra_pixels(WICRect)\ninto caller buffer"]
    W_CALL -- "First call" --> H_GRID_FORK["Check dims <= 16384px\nExtract all tile Annex-B payloads"]
    H_GRID_FORK --> FORK["Parallel Fork: std::thread::scope\n(up to 8 workers, 1 HevcMft each)"]
    FORK --> W1["Worker 1..N: decode tile\nNV12 -> Q8 fixed-point BGRA"]
    W1 --> JOIN["Join: clipped blit into\nispe-sized canvas"]
    JOIN --> ROT["32x32 cache-tiled\nirot / imir transform"]
    ROT --> CACHE_STORE["Store in OnceLock"]
    CACHE_STORE --> W_COPY
    W_COPY --> END_OK

    %% MOV Fast Thumbnail Path
    EXT -- "MovThumbnailProvider\n(Explorer .MOV)" --> M_OPEN["MFCreateMFByteStreamOnStream\nIMFSourceReader (video stream only)"]
    M_OPEN --> M_CODEC{"Native video\ncodec?"}
    M_CODEC -- "HEVC / HEVC_ES" --> M_KEY["Read first CleanPoint IDR sample\nPrepend Seq Header if needed"]
    M_KEY --> M_DEC["Decode 1 keyframe via HevcMft\nDirect NV12 -> scaled BGRA (<=cx)\n+ HLG/PQ HDR LUT if HDR"]
    M_DEC --> M_BLK{"mean_luma < 14\nAND dur >= 1.5s?"}
    M_BLK -- "Yes (fade-in)" --> M_SEEK["Seek to 10% duration\nDecode next CleanPoint keyframe"]
    M_BLK -- "No" --> M_ROT["Apply MF_MT_VIDEO_ROTATION\n(0/90/180/270 deg CW)"]
    M_SEEK --> M_ROT
    M_CODEC -- "H.264 / Other" --> M_RGB["IMFSourceReader + Advanced Video\nProcessing -> RGB32 -> scale_to_fit"]
    M_RGB --> M_ROT
    M_ROT --> M_DIB["Create top-down 32bpp HBITMAP\nReturn WTSAT_RGB"]
    M_DIB --> END_OK
```

---

## 10. State Machine Diagram

Shows the **strict lifecycle states** of `HeicWicDecoder`, `HeicWicFrame`, `HeicThumbnailProvider`/`MovThumbnailProvider`, and the DLL-wide `OBJECT_COUNT` unload guard.

```mermaid
stateDiagram-v2
    [*] --> Unloaded : DLL not in memory

    state "DLL Loaded (OBJECT_COUNT >= 0)" as Loaded {
        [*] --> Idle : DllGetClassObject creates Factory\n(OBJECT_COUNT++)

        state "HeicWicDecoder Lifecycle" as WicDec {
            [*] --> Uninitialized : HeicWicDecoder::new()
            Uninitialized --> Probed : QueryCapability(stream)\n[restores seek pos via StreamPosGuard]
            Probed --> Uninitialized : returns capability bitmask\n(0x13 or 0x00)
            Uninitialized --> Initialized : Initialize(stream)\n[parses Arc<ParsedHeic>]
            Probed --> Initialized : Initialize(stream)
            Initialized --> FrameCreated : GetFrame(0)\n[shares Arc<ParsedHeic> + Arc<Mutex<ComStream>>]
            Initialized --> ThumbDecoded : GetThumbnail()\n[fast embedded thmb -> BgraBitmapSource]
            ThumbDecoded --> Initialized : returns IWICBitmapSource
            FrameCreated --> Initialized : frame runs independently
        }

        state "HeicWicFrame OnceLock Cache" as WicFrm {
            [*] --> MetadataOnly : GetSize / GetPixelFormat\n(zero tile decoding)
            MetadataOnly --> DecodingGrid : First CopyPixels()
            DecodingGrid --> PixelsCached : Ok(BgraImage) stored in OnceLock
            DecodingGrid --> FailedCached : Err(HRESULT) stored in OnceLock
            PixelsCached --> PixelsCached : Subsequent strip CopyPixels()\n(O(1) memcpy, ~7ms total)
        }

        state "ThumbnailProvider (HEIC / MOV)" as ThumbProv {
            [*] --> AwaitingStream : new() (OBJECT_COUNT++)
            AwaitingStream --> Ready : IInitializeWithStream::Initialize(stream)
            Ready --> Ready : GetThumbnail(cx) -> HBITMAP\n(rewinds stream to 0 each call)
            Ready --> AlreadyInitErr : 2nd Initialize() -> ERROR_ALREADY_INITIALIZED
        }

        Idle --> CanUnload : All COM refs dropped\n(OBJECT_COUNT == 0)
    }

    CanUnload --> Unloaded : DllCanUnloadNow() == S_OK
```
