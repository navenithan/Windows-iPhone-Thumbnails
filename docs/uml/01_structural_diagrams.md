# Structural UML Diagrams (1–7) — `Windows-iPhone-Thumbnails`

Structural diagrams describe the **static architecture** of the system: what types, modules, components, processes, and stereotypes exist and how they connect.

---

## 1. Class Diagram

Shows the primary Rust structs, enums, and COM implementation classes across `heif-parser`, `mf-decoder`, and `shell-ext` (note: in Rust, structs hold data and `impl` blocks attach methods/traits, similar to Java classes and interfaces).

```mermaid
classDiagram
    direction TB

    namespace heif_parser {
        class FourCC {
            +bytes: [u8; 4]
            +from_bytes(b) FourCC
        }
        class BoxHeader {
            +box_type: FourCC
            +offset: u64
            +size: u64
            +header_size: u64
            +payload_offset: u64
            +payload_size: u64
        }
        class HeifItemTable {
            +file_len: u64
            +major_brand: FourCC
            +primary_item_id: u32
            +thumbnail_item_id: Option~u32~
            +primary_grid: Option~GridLayout~
            +items: BTreeMap~u32, ItemInfo~
            +locations: BTreeMap~u32, ItemLocation~
            +read_item_bytes(reader, id, max) Vec~u8~
        }
        class HevcConfig {
            +general_profile_idc: u8
            +general_level_idc: u8
            +bit_depth_luma: u8
            +nalu_length_size: u8
            +vps: Vec~Vec~u8~~
            +sps: Vec~Vec~u8~~
            +pps: Vec~Vec~u8~~
            +has_parameter_sets() bool
        }
        class ParsedHeic {
            +items: HeifItemTable
            +properties: BTreeMap~u32, ItemProperties~
            +coded_dimensions() Option~ImageDimensions~
            +display_dimensions() Option~ImageDimensions~
            +extract_thumbnail_annex_b(reader) Vec~u8~
            +extract_item_annex_b(reader, id, max) Vec~u8~
        }
        class HeifError {
            <<enumeration>>
            Io(io::Error)
            UnexpectedEof
            InvalidBox
            UnsupportedFormat
        }
    }

    namespace mf_decoder {
        class BgraImage {
            -width: u32
            -height: u32
            -pixels: Vec~u8~
            +try_new(w, h, px) Result~BgraImage~
            +width() u32
            +height() u32
            +stride() u32
            +pixels() &[u8]
        }
        class MfSession {
            <<RAII>>
            -_com: ComGuard
            +startup() Result~MfSession~
        }
        class HevcMft {
            -transform: IMFTransform
            -friendly_name: String
            -frame_width: u32
            -frame_height: u32
            -output_stride: u32
            +create(session, w, h) Result~HevcMft~
            +decode_annex_b(bytes, matrix) Result~BgraImage~
            +decode_annex_b_scaled(bytes, matrix, hdr, cx) Result
            +flush() Result~()~
        }
        class MovMetadata {
            +duration_100ns: Option~u64~
            +codec: VideoCodec
            +coded_width: u32
            +coded_height: u32
            +rotation_cw_degrees: u32
            +primaries: u32
            +transfer_function: u32
            +is_hdr() bool
        }
        class DecodeError {
            <<enumeration>>
            Heif(HeifError)
            MediaFoundation
            DimensionsExceeded
            InvalidBuffer
            NoHevcMftFound
            Unsupported
        }
    }

    namespace shell_ext {
        class TerasynClassFactory {
            <<COM IClassFactory>>
            -kind: ClassKind
            +CreateInstance(outer, riid, ppv)
            +LockServer(lock)
        }
        class ComStream {
            -inner: IStream
            +as_reader() IStreamReader
            +raw() &IStream
        }
        class HeicWicDecoder {
            <<COM IWICBitmapDecoder>>
            -state: Mutex~Option~InitializedHeic~~
            +QueryCapability(stream) u32
            +Initialize(stream, opts)
            +GetFrame(index) IWICBitmapFrameDecode
            +GetThumbnail() IWICBitmapSource
        }
        class HeicWicFrame {
            <<COM IWICBitmapFrameDecode>>
            -parsed: Arc~ParsedHeic~
            -stream: Arc~Mutex~ComStream~~
            -decoded: OnceLock~Result~BgraImage, i32~~
            +GetSize(w, h)
            +CopyPixels(rc, stride, buf)
            +GetThumbnail() IWICBitmapSource
        }
        class HeicThumbnailProvider {
            <<COM IThumbnailProvider>>
            -stream: Mutex~Option~ComStream~~
            +Initialize(stream, mode)
            +GetThumbnail(cx, hbmp, alpha)
        }
        class MovThumbnailProvider {
            <<COM IThumbnailProvider>>
            -stream: Mutex~Option~ComStream~~
            +Initialize(stream, mode)
            +GetThumbnail(cx, hbmp, alpha)
        }
        class BgraBitmapSource {
            <<COM IWICBitmapSource>>
            -image: BgraImage
            +GetSize(w, h)
            +CopyPixels(rc, stride, buf)
        }
    }

    ParsedHeic *-- HeifItemTable : owns
    ParsedHeic o-- HevcConfig : properties
    HeifItemTable ..> BoxHeader : parsed from
    BoxHeader --> FourCC : box_type
    DecodeError --> HeifError : wraps
    HevcMft ..> MfSession : requires active
    HevcMft --> BgraImage : decodes into
    TerasynClassFactory ..> HeicWicDecoder : creates (CLSID_HEIC_WIC)
    TerasynClassFactory ..> HeicThumbnailProvider : creates (CLSID_HEIC_THUMB)
    TerasynClassFactory ..> MovThumbnailProvider : creates (CLSID_MOV_THUMB)
    HeicWicDecoder --> HeicWicFrame : GetFrame(0)
    HeicWicDecoder --> BgraBitmapSource : GetThumbnail()
    HeicWicFrame o-- ParsedHeic : Arc shared
    HeicWicFrame o-- ComStream : Arc<Mutex>
    HeicWicFrame *-- BgraImage : OnceLock cached
    HeicThumbnailProvider *-- ComStream : Mutex
    MovThumbnailProvider *-- ComStream : Mutex
```

---

## 2. Composite Structure Diagram

Shows the **internal runtime composition, synchronization primitives, and COM interface ports** inside our three exported COM objects hosted in `iphone_media_ext.dll`.

```mermaid
flowchart LR
    subgraph DLL["iphone_media_ext.dll (cdylib) — Atomic OBJECT_COUNT"]
        direction TB
        P_EXP["Port: DllGetClassObject / DllCanUnloadNow"]

        subgraph DEC["HeicWicDecoder (ThreadingModel = Both)"]
            P_WIC["Port: IWICBitmapDecoder"]
            M_DEC["state: Mutex<Option<InitializedHeic>>"]
            ARC_P["Arc<ParsedHeic>"]
            ARC_S["Arc<Mutex<ComStream>>"]
            M_DEC --> ARC_P
            M_DEC --> ARC_S
        end

        subgraph FRM["HeicWicFrame"]
            P_FRM["Port: IWICBitmapFrameDecode + IWICBitmapSource"]
            F_P["parsed: Arc<ParsedHeic>"]
            F_S["stream: Arc<Mutex<ComStream>>"]
            F_CACHE["decoded: OnceLock<Result<BgraImage, i32>>"]
            P_FRM --> F_P
            P_FRM --> F_CACHE
            F_CACHE -. "lazy 1x stitch" .-> F_S
        end

        subgraph HTH["HeicThumbnailProvider"]
            P_HI["Port: IInitializeWithStream"]
            P_HT["Port: IThumbnailProvider"]
            H_S["stream: Mutex<Option<ComStream>>"]
            H_BUF["BufReader<IStreamReader> (32 KiB)"]
            H_DIB["create_top_down_dib() -> HBITMAP"]
            P_HI --> H_S
            P_HT --> H_BUF
            H_BUF --> H_S
            P_HT --> H_DIB
        end

        subgraph MTH["MovThumbnailProvider"]
            P_MI["Port: IInitializeWithStream"]
            P_MT["Port: IThumbnailProvider"]
            M_S["stream: Mutex<Option<ComStream>>"]
            M_MF["MFCreateMFByteStreamOnStream(IStream)"]
            M_DIB["create_top_down_dib() -> HBITMAP"]
            P_MI --> M_S
            P_MT --> M_MF
            M_MF --> M_S
            P_MT --> M_DIB
        end

        P_EXP --> DEC
        P_EXP --> HTH
        P_EXP --> MTH
        ARC_P -. "Arc::clone" .-> F_P
        ARC_S -. "Arc::clone" .-> F_S
    end
```

---

## 3. Object Diagram

Shows a **concrete runtime instance snapshot** at the moment Windows Photos has opened a real iPhone photo (`portrait.heic`: `671,376` bytes, `7×5 = 35` tiles, `irot = 270° CCW`) and rendered frame 0.

```mermaid
flowchart TB
    O_CNT["global OBJECT_COUNT : AtomicUsize\n─────────────────────────\nvalue = 2\nDllCanUnloadNow() = S_FALSE"]

    O_DEC["decoder1 : HeicWicDecoder\n─────────────────────────\nCLSID = {A3C7E814-...-9071}\nQueryCapability() = 0x00000013"]

    O_FRM["frame0 : HeicWicFrame\n─────────────────────────\nGetSize() = (2320, 3088)\nGetPixelFormat() = 32bppBGRA\nGetResolution() = (96.0, 96.0)"]

    O_PARSED["parsed : Arc<ParsedHeic>\n─────────────────────────\nfile_len = 671376\nmajor_brand = 'heic'\nprimary_item_id = 36 ('grid')\nthumbnail_item_id = Some(37)\ncoded = 3088x2320\nirot = Deg270Ccw\ndisplay = 2320x3088"]

    O_GRID["grid : GridLayout\n─────────────────────────\ncols = 7, rows = 5\ntile_item_ids.len() = 35\ntile_size = 512x512\noutput = 3088x2320"]

    O_HVCC["primary_hvcc : HevcConfig\n─────────────────────────\nprofile = 3, level = 90\nbit_depth_luma = 8\nnalu_length_size = 4\nVPS=1(23B) SPS=1(34B) PPS=1(9B)"]

    O_IMG["cached_bgra : BgraImage\n─────────────────────────\nwidth = 2320, height = 3088\nstride = 9280\npixels.len() = 28,656,640 B"]

    O_CNT -. "tracks" .-> O_DEC
    O_CNT -. "tracks" .-> O_FRM
    O_DEC --> O_PARSED
    O_FRM --> O_PARSED
    O_PARSED --> O_GRID
    O_PARSED --> O_HVCC
    O_FRM --> O_IMG
```

---

## 4. Component Diagram

Shows the **provided and required interfaces** between our 4 workspace crates, Windows OS frameworks, and the external HEVC MFT DLL. Notice that `Windows-iPhone-Thumbnails` contains **zero C/C++ codec code** — it only consumes the standard Windows `IMFTransform` contract.

```mermaid
flowchart LR
    subgraph OS_CLIENTS["Windows OS Consumers"]
        EXP["File Explorer\n(explorer.exe)"]
        PHO["Windows Photos / Paint\n(WIC Clients)"]
    end

    subgraph WORKSPACE["Windows-iPhone-Thumbnails Workspace"]
        SE["«component»\nshell-ext\n(iphone_media_ext.dll)"]
        MF["«component»\nmf-decoder\n(rlib)"]
        HP["«component»\nheif-parser\n(rlib, pure Rust)"]
        CLI["«component»\ncli-harness\n(cli-harness.exe)"]
    end

    subgraph WIN_OS["Windows OS Frameworks"]
        WIC["windowscodecs.dll\n(IWICImagingFactory)"]
        MFPLAT["mfplat.dll / mfreadwrite.dll\n(MFTEnumEx, IMFSourceReader)"]
        GDI["gdi32.dll\n(CreateDIBSection)"]
    end

    EXT["«external component»\nRegistered HEVC MFT\n(OEM / MS Store / Terasyn-HEVC-MFT)"]

    EXP -- "IInitializeWithStream\nIThumbnailProvider" --> SE
    PHO -- "IWICImagingFactory" --> WIC
    WIC -- "IWICBitmapDecoder\nIWICBitmapFrameDecode" --> SE
    SE -- "CreateDIBSection" --> GDI
    SE --> MF
    SE --> HP
    MF --> HP
    CLI --> SE
    CLI --> MF
    CLI --> HP
    MF -- "MFTEnumEx / IMFSourceReader" --> MFPLAT
    MFPLAT -- "IMFTransform\n(HEVC -> NV12)" --> EXT
```

---

## 5. Deployment Diagram

Shows **where binaries, registry keys, ACLs, and runtime processes physically live** on a 64-bit Windows 11 machine, including AppContainer process isolation.

```mermaid
flowchart TB
    subgraph HOST["«device» Windows 11 x64 Machine"]
        subgraph FS["«artifact store» C:\\Program Files\\TerasynMediaCodecs\\"]
            DLL_EXT["«artifact» iphone_media_ext.dll\nACL: *S-1-15-2-1:(RX) ALL APPLICATION PACKAGES"]
            DLL_MFT["«artifact» terasyn_hevc_mft.dll (optional external MFT)\nACL: *S-1-15-2-1:(RX) ALL APPLICATION PACKAGES"]
        end

        subgraph REG["«registry» HKLM\\SOFTWARE\\Classes\\"]
            R_WIC["CLSID\\{A3C7E814-...} + CATID_WICBitmapDecoders\nPatterns: ftypheic, ftypmif1, ftypheix"]
            R_HTH["CLSID\\{B4D8F925-...}\n.heic / .heif + SystemFileAssociations ShellEx"]
            R_MTH["CLSID\\{C5E90A36-...}\n.mov + SystemFileAssociations ShellEx"]
            R_MFT["MFT_CATEGORY_VIDEO_DECODER\nHEVC / HEVS -> NV12"]
        end

        subgraph PROC_EXP["«process» explorer.exe (User Desktop)"]
            CACHE["thumbcache_*.db\n(%LOCALAPPDATA%\\Microsoft\\Windows\\Explorer)"]
        end

        subgraph PROC_HOST["«executionEnvironment» dllhost.exe\n(Isolated COM Thumbnail Surrogate)"]
            LOAD_TH["Loads iphone_media_ext.dll\nHeicThumbnailProvider / MovThumbnailProvider"]
        end

        subgraph PROC_APP["«executionEnvironment» Photos.exe / mspaint.exe\n(AppContainer Sandbox)"]
            LOAD_WIC["Loads iphone_media_ext.dll via WIC\nHeicWicDecoder -> HeicWicFrame"]
        end

        PROC_EXP -- "COM Out-of-Proc RPC (IStream)" --> PROC_HOST
        PROC_HOST -. "reads ACL-granted DLL" .-> DLL_EXT
        PROC_APP -. "reads ACL-granted DLL" .-> DLL_EXT
        LOAD_TH -. "MFTEnumEx" .-> DLL_MFT
        LOAD_WIC -. "MFTEnumEx" .-> DLL_MFT
        PROC_HOST -. "lookup CLSID" .-> R_HTH
        PROC_HOST -. "lookup CLSID" .-> R_MTH
        PROC_APP -. "WIC discovery" .-> R_WIC
        DLL_MFT -. "registered in" .-> R_MFT
    end
```

---

## 6. Package Diagram

Shows the **strict 4-crate Cargo workspace hierarchy** and module-level dependency rules (`heif-parser` has zero dependencies and forbids `unsafe`; `mf-decoder` has zero Shell/WIC dependencies; `shell-ext` is a thin COM adapter).

```mermaid
flowchart TB
    subgraph WS["«workspace» Windows-iPhone-Thumbnails (edition = 2024, resolver = 3)"]
        subgraph P_HP["«package» heif-parser (#![forbid(unsafe_code)], 0 deps)"]
            M_ERR["error"]
            M_BOX["boxes"]
            M_ITM["items"]
            M_PRP["props"]
            M_ANX["annexb"]
            M_ANX --> M_PRP
            M_PRP --> M_ITM
            M_ITM --> M_BOX
            M_BOX --> M_ERR
        end

        subgraph P_MF["«package» mf-decoder (windows: MF + COM only)"]
            M_MFT["mft"]
            M_COL["color"]
            M_DEC["decode"]
            M_STI["stitch"]
            M_MOV["mov"]
            M_STI --> M_DEC
            M_MOV --> M_DEC
            M_DEC --> M_MFT
            M_DEC --> M_COL
        end

        subgraph P_SE["«package» shell-ext (cdylib: iphone_media_ext.dll)"]
            M_STR["stream"]
            M_BMP["bitmap"]
            M_DIB["dib"]
            M_WDEC["decoder"]
            M_WFRM["frame"]
            M_HTH["thumb"]
            M_MTH["mov_thumb"]
            M_WDEC --> M_WFRM
            M_WDEC --> M_BMP
            M_WDEC --> M_STR
            M_HTH --> M_DIB
            M_HTH --> M_STR
            M_MTH --> M_DIB
            M_MTH --> M_STR
        end

        subgraph P_CLI["«package» cli-harness (bin: cli-harness.exe)"]
            M_MAIN["main (png + windows test runner)"]
        end
    end

    P_MF --> P_HP
    P_SE --> P_MF
    P_SE --> P_HP
    P_CLI --> P_SE
    P_CLI --> P_MF
    P_CLI --> P_HP
```

---

## 7. Profile Diagram

Defines the **domain-specific UML stereotypes and constraints** enforced by Cargo lints, Rust attributes, and Windows COM rules in this repository.

```mermaid
classDiagram
    class Metaclass_Component["«metaclass» Component"]
    class Metaclass_Class["«metaclass» Class"]
    class Metaclass_Operation["«metaclass» Operation"]

    class ForbidUnsafe["«stereotype» forbid_unsafe"] {
        +attr = "#![forbid(unsafe_code)]"
        +zero_external_deps = true
    }
    class PanicFreeLib["«stereotype» panic_free_lib"] {
        +deny_unwrap_used = true
        +deny_expect_used = true
        +deny_indexing_slicing = true
        +release_panic = "abort"
    }
    class ComObject["«stereotype» COM"] {
        +macro = "#[implement(...)]"
        +threading_model = "Both"
        +tracks_OBJECT_COUNT = true
    }
    class RaiiGuard["«stereotype» RAII"] {
        +implements_Drop = true
        +deterministic_cleanup = true
    }
    class AuditedUnsafe["«stereotype» audited_unsafe"] {
        +deny_unsafe_op_in_unsafe_fn = true
        +requires_SAFETY_comment = true
    }
    class AppContainerSafe["«stereotype» AppContainer"] {
        +uses_IStream_only = true
        +no_file_path_io = true
        +acl_all_app_packages_rx = true
    }

    ForbidUnsafe --|> Metaclass_Component : extends
    PanicFreeLib --|> Metaclass_Component : extends
    ComObject --|> Metaclass_Class : extends
    RaiiGuard --|> Metaclass_Class : extends
    AppContainerSafe --|> Metaclass_Class : extends
    AuditedUnsafe --|> Metaclass_Operation : extends
```
