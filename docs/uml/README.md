# UML 2.5 Architecture Diagrams — `Windows-iPhone-Thumbnails`

This folder contains **all 14 standard UML 2.5 diagrams** for `Windows-iPhone-Thumbnails`, written in GitHub-native Mermaid so they render directly on GitHub, VS Code, and Markdown viewers.

If you are learning Rust or reading this repository for the first time, start with **[`01_structural_diagrams.md`](./01_structural_diagrams.md)** (how the crates and structs fit together), then **[`02_behavioral_diagrams.md`](./02_behavioral_diagrams.md)** (how files flow through the pipeline), and finally **[`03_interaction_diagrams.md`](./03_interaction_diagrams.md)** (how Windows Explorer, Photos, COM, WIC, and Media Foundation talk to our DLL step-by-step).

---

## Complete Index of All 14 UML 2.5 Diagrams

### Part 1 — Structural Diagrams (7 Diagrams) → [`01_structural_diagrams.md`](./01_structural_diagrams.md)
| # | UML Diagram | What You Will Understand From It |
| :-: | :--- | :--- |
| 1 | **Class Diagram** | Core structs, enums, traits, fields, and relationships across `heif-parser`, `mf-decoder`, and `shell-ext` |
| 2 | **Composite Structure Diagram** | Internal parts, locks (`Mutex`, `OnceLock`), and COM ports inside `HeicWicDecoder`, `HeicWicFrame`, and `HeicThumbnailProvider` |
| 3 | **Object Diagram** | Concrete runtime snapshot decoding a real iPhone `portrait.heic` (7×5 = 35 tiles, `irot = 270° CCW`, `OBJECT_COUNT = 2`) |
| 4 | **Component Diagram** | Provided and required interfaces across the 4 Cargo crates, `iphone_media_ext.dll`, Windows OS subsystems, and external HEVC MFT |
| 5 | **Deployment Diagram** | Physical runtime processes & security boundaries (`explorer.exe`, `dllhost.exe` AppContainer surrogate, `Photos.exe`, `Program Files`, HKLM Registry) |
| 6 | **Package Diagram** | Cargo workspace layout, strict 4-crate dependency boundaries, and zero-unsafe / zero-C++ isolation rules |
| 7 | **Profile Diagram** | Custom UML stereotypes used throughout this Rust + Windows COM architecture (`«cdylib»`, `«forbid_unsafe»`, `«COM»`, `«RAII»`, `«AppContainer»`) |

### Part 2 — Behavioral Diagrams (3 Diagrams) → [`02_behavioral_diagrams.md`](./02_behavioral_diagrams.md)
| # | UML Diagram | What You Will Understand From It |
| :-: | :--- | :--- |
| 8 | **Use Case Diagram** | End-user, OS Shell, Photos app, and Developer CLI actors and every supported capability |
| 9 | **Activity Diagram** | End-to-end decision and parallel execution flow (including 8-worker tile stitching & `.MOV` black-frame retry) |
| 10 | **State Machine Diagram** | Lifecycle state transitions for `HeicWicDecoder`, `HeicWicFrame` (`OnceLock` cache), and DLL `OBJECT_COUNT` unloading |

### Part 3 — Interaction Diagrams (4 Diagrams) → [`03_interaction_diagrams.md`](./03_interaction_diagrams.md)
| # | UML Diagram | What You Will Understand From It |
| :-: | :--- | :--- |
| 11 | **Sequence Diagram** | Time-ordered call traces for fast `.HEIC` thumbnails, full-res Windows Photos WIC decoding, and fast `.MOV` thumbnails |
| 12 | **Communication Diagram** | Numbered message links showing how `Explorer`, `ComStream`, `ParsedHeic`, `HevcMft`, `Color`, and `DIB` collaborate |
| 13 | **Interaction Overview Diagram** | High-level workflow combining decision branches with referenced sub-interactions (`sd ParseHEIC`, `sd DecodeThmb`, `sd StitchGrid`, `sd DecodeMOV`) |
| 14 | **Timing Diagram** | Real measured millisecond budgets across cold vs warm Explorer thumbnails, full 12MP grid stitching, and `.MOV` keyframe decoding |

---

> **Tip for Learners:** Pair these diagrams with the **[Developer & Rust Learning Guide](../DEVELOPER_GUIDE.md)** and generate live hoverable HTML API docs locally with:
> ```powershell
> cargo doc --workspace --no-deps --open
> ```
