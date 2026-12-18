//! Local terminal verification runner (`cli-harness`) for `Windows-iPhone-Thumbnails`.
//!
//! Provides command-line subcommands that exercise every layer of the workspace
//! directly from the terminal without registering DLLs or restarting `explorer.exe`:
//! - **ISO-BMFF parsing** (`dump-heic`, `inspect-heic`, `dump-annexb`) via `heif_parser`
//! - **Media Foundation decoding** (`probe-mft`, `heic-thumb`, `heic-full`, `inspect-mov`,
//!   `mov-thumb`) via `mf_decoder`
//! - **In-process COM / WIC / Shell testing** (`wic-test`, `thumb-provider`, `mov-provider`,
//!   `harden-test`) calling `iphone_media_ext::get_class_object` directly and verifying
//!   zero COM reference leaks via `DllCanUnloadNow`
//! - **System-wide WIC discovery** (`wic-discover`) exercising the installed registry codec
//!   through Windows' real `IWICImagingFactory`

use std::collections::BTreeMap;
use std::env;
use std::ffi::c_void;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::ptr;
use std::time::Instant;

/// Default prefix size in bytes copied by `make-truncated` when `[bytes]` is omitted.
const DEFAULT_TRUNCATE_BYTES: u64 = 512;

/// Binary entry point: collects CLI arguments, runs the requested subcommand, and maps errors to [`ExitCode`].
///
/// # Returns
/// `ExitCode::SUCCESS` (`0`) on `Ok(())`, or `ExitCode::FAILURE` (`1`) after printing the
/// error message to `stderr`.
fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

/// Dispatches the first positional CLI argument to its verification subcommand handler.
///
/// # Arguments
/// - `args`: Command-line arguments excluding `argv[0]` (the executable path).
///
/// # Returns
/// `Ok(())` when help is displayed or the selected subcommand completes successfully.
///
/// # Errors
/// Returns a human-readable `String` describing unknown commands, usage mistakes, or
/// verification failures.
fn run(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        return Ok(());
    };

    match cmd {
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        "make-truncated" => cmd_make_truncated(&args[1..]),
        "dump-heic" => cmd_dump_heic(&args[1..]),
        "inspect-heic" => cmd_inspect_heic(&args[1..]),
        "dump-annexb" => cmd_dump_annexb(&args[1..]),
        "probe-mft" => cmd_probe_mft(),
        "heic-thumb" => cmd_heic_thumb(&args[1..]),
        "heic-full" => cmd_heic_full(&args[1..]),
        "wic-test" => cmd_wic_test(&args[1..]),
        "wic-discover" => cmd_wic_discover(&args[1..]),
        "thumb-provider" => cmd_thumb_provider(&args[1..]),
        "mov-provider" => cmd_mov_provider(&args[1..]),
        "inspect-mov" => cmd_inspect_mov(&args[1..]),
        "mov-thumb" => cmd_mov_thumb(&args[1..]),
        "harden-test" => cmd_harden_test(),
        other => Err(format!(
            "unknown subcommand '{other}'. Run `cli-harness --help` to list commands."
        )),
    }
}

/// Prints the CLI subcommand help menu and the active `MAX_IMAGE_EDGE` safety limit to stdout.
fn print_usage() {
    println!(
        "cli-harness — Windows-iPhone-Thumbnails verification runner\n\
         \n\
         Active commands:\n\
           make-truncated <input> <output> [bytes]  Copy the first N bytes (default 512) to create a truncated test sample\n\
           dump-heic      <file.heic>               [Stage 4.1] Print ISO-BMFF box tree\n\
           inspect-heic   <file.heic>               [Stage 4.2–4.3] Inspect items, tile grid, properties, and hvcC\n\
           dump-annexb    <file.heic> <out.h265> [--tile N]\n\
                                                    [Stage 4.4] Export Annex-B HEVC bitstream (default: thmb)\n\
           probe-mft                                [Stage 5.1] Activate HEVC MFT and negotiate NV12\n\
           heic-thumb     <file.heic> <out.png>     [Stage 5.2] Decode embedded thumbnail to PNG\n\
           heic-full      <file.heic> <out.png>     [Stage 5.3] Decode & stitch full HEIC image to PNG\n\
           wic-test       <file.heic> <out_full.png> [out_strips.png]\n\
                                                    [Stage 6.1–6.2] Test WIC decoder + full vs 64px-strip CopyPixels\n\
           wic-discover   <file.heic> <out.png>     [Stage 6.3] Discover DLL via IWICImagingFactory & encode via WIC PNG\n\
           thumb-provider <file.heic> [cx]          [Fast Thumb] Benchmark HeicThumbnailProvider (IThumbnailProvider -> HBITMAP)\n\
           mov-provider   <file.mov> [cx]           [Stage 3.2] Benchmark MovThumbnailProvider (IThumbnailProvider -> HBITMAP)\n\
           inspect-mov    <file.mov>                [Stage 2.1] Inspect MOV codec, duration, rotation, HDR metadata & samples\n\
           mov-thumb      <file.mov> <out.png> [cx] [Stage 2.2–2.3] Decode upright scaled MOV thumbnail to PNG (default cx=256)\n\
           harden-test                              [Stage 7.2] Run 0-byte, truncated, .txt, oversized, and leak hardening checks\n\
         \n\
         Workspace sanity: max image edge cap = {}px",
        mf_decoder::MAX_IMAGE_EDGE
    );
}

/// Runs `dump-heic <file.heic>`: parses and prints the indented ISO-BMFF box hierarchy.
///
/// # Arguments
/// - `args`: Expected `[file_path]`.
///
/// # Errors
/// Returns an error if the argument is missing, the file cannot be opened, or box parsing fails.
fn cmd_dump_heic(args: &[String]) -> Result<(), String> {
    let Some(path) = args.first() else {
        return Err("usage: cli-harness dump-heic <file.heic>".to_string());
    };

    let file = File::open(path).map_err(|err| format!("failed to open '{path}': {err}"))?;
    let mut reader = BufReader::new(file);
    let tree = heif_parser::parse_box_tree(&mut reader)
        .map_err(|err| format!("failed to parse '{path}': {err}"))?;

    print!("{}", heif_parser::format_box_tree(&tree));
    Ok(())
}

/// Runs `inspect-heic <file.heic>`: prints parsed brands, items, tile grid, properties, `hvcC`, and thumbnail info.
///
/// # Arguments
/// - `args`: Expected `[file_path]`.
///
/// # Errors
/// Returns an error if the argument is missing, the file cannot be opened, or HEIC parsing fails.
fn cmd_inspect_heic(args: &[String]) -> Result<(), String> {
    let Some(path) = args.first() else {
        return Err("usage: cli-harness inspect-heic <file.heic>".to_string());
    };

    let file = File::open(path).map_err(|err| format!("failed to open '{path}': {err}"))?;
    let mut reader = BufReader::new(file);
    let parsed = heif_parser::parse_heic(&mut reader)
        .map_err(|err| format!("failed to inspect '{path}': {err}"))?;
    let table = &parsed.items;

    let compat: Vec<String> = table
        .compatible_brands
        .iter()
        .map(ToString::to_string)
        .collect();
    println!("File           : {path} ({} bytes)", table.file_len);
    println!(
        "Brands (ftyp)  : major={}  compatible=[{}]",
        table.major_brand,
        compat.join(", ")
    );

    let primary_type = table
        .items
        .get(&table.primary_item_id)
        .map_or_else(|| "unknown".to_string(), |i| i.item_type.to_string());
    println!(
        "Primary Item   : id={}  type={}  loc={}",
        table.primary_item_id,
        primary_type,
        format_location(table.locations.get(&table.primary_item_id))
    );

    let coded = parsed
        .coded_dimensions()
        .map_or_else(|| "unknown".to_string(), |d| d.to_string());
    let display = parsed
        .display_dimensions()
        .map_or_else(|| "unknown".to_string(), |d| d.to_string());
    let primary_props = parsed.primary_properties();
    let irot = primary_props
        .and_then(|p| p.irot)
        .unwrap_or(heif_parser::Rotation::Deg0);
    let imir = primary_props
        .and_then(|p| p.imir)
        .map_or_else(|| "none".to_string(), |m| m.to_string());
    println!("Dimensions     : coded(ispe)={coded}  display={display}");
    println!("Orientation    : irot={irot}  imir={imir}");

    if let Some(grid) = &table.primary_grid {
        let total_tile_bytes: u64 = grid
            .tile_item_ids
            .iter()
            .filter_map(|id| {
                table
                    .locations
                    .get(id)
                    .and_then(heif_parser::ItemLocation::total_len)
            })
            .sum();
        let tile_dims = parsed
            .primary_tile_dimensions()
            .map_or_else(|| "unknown".to_string(), |d| d.to_string());
        println!(
            "Grid Layout    : {}x{} = {} tiles (tile={tile_dims})  output={}x{}  total_tile_bytes={}",
            grid.columns,
            grid.rows,
            grid.tile_item_ids.len(),
            grid.output_width,
            grid.output_height,
            total_tile_bytes
        );
        if let Some(&first_id) = grid.tile_item_ids.first() {
            println!(
                "  First Tile   : id={}  loc={}",
                first_id,
                format_location(table.locations.get(&first_id))
            );
        }
        if let Some(&last_id) = grid.tile_item_ids.last() {
            println!(
                "  Last Tile    : id={}  loc={}",
                last_id,
                format_location(table.locations.get(&last_id))
            );
        }
    } else {
        println!("Grid Layout    : none (single-image primary item)");
    }

    match parsed.primary_hvcc() {
        Some(cfg) => println!("Primary hvcC   : {}", format_hvcc(cfg)),
        None => println!("Primary hvcC   : missing"),
    }

    match table.thumbnail_item_id {
        Some(thumb_id) => {
            let thumb_type = table
                .items
                .get(&thumb_id)
                .map_or_else(|| "unknown".to_string(), |i| i.item_type.to_string());
            let thumb_props = parsed.thumbnail_properties();
            let thumb_ispe = thumb_props
                .and_then(|p| p.ispe)
                .map_or_else(|| "unknown".to_string(), |d| d.to_string());
            let thumb_irot = thumb_props
                .and_then(|p| p.irot)
                .unwrap_or(heif_parser::Rotation::Deg0);
            println!(
                "Thumbnail      : id={thumb_id}  type={thumb_type}  ispe={thumb_ispe}  irot={thumb_irot}  loc={}",
                format_location(table.locations.get(&thumb_id))
            );
            if let Some(cfg) = thumb_props.and_then(|p| p.hvcc.as_ref()) {
                println!("  Thumb hvcC   : {}", format_hvcc(cfg));
            }
        }
        None => println!("Thumbnail      : none"),
    }

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for info in table.items.values() {
        *counts.entry(info.item_type.to_string()).or_insert(0) += 1;
    }
    let summary: Vec<String> = counts.iter().map(|(k, v)| format!("{k}={v}")).collect();
    println!(
        "Items (iinf)   : {} total ({})",
        table.items.len(),
        summary.join(", ")
    );

    let total_extents: usize = table.locations.values().map(|l| l.extents.len()).sum();
    println!(
        "Locations      : {} items / {} extents verified within 0..{}",
        table.locations.len(),
        total_extents,
        table.file_len
    );
    Ok(())
}

/// Formats a parsed HEVC decoder configuration (`hvcC` box) into a single-line diagnostic string.
///
/// # Arguments
/// - `cfg`: Parsed `heif_parser::HevcConfig` containing profile, level, bit depth, and VPS/SPS/PPS sets.
///
/// # Returns
/// Human-readable summary showing codec profile, bit depth, NALU length prefix width, and parameter set sizes.
fn format_hvcc(cfg: &heif_parser::HevcConfig) -> String {
    let vps_bytes: usize = cfg.vps.iter().map(Vec::len).sum();
    let sps_bytes: usize = cfg.sps.iter().map(Vec::len).sum();
    let pps_bytes: usize = cfg.pps.iter().map(Vec::len).sum();
    format!(
        "profile={} level={} {}-bit nalu_len={}B  VPS={}({}B) SPS={}({}B) PPS={}({}B)  valid={}",
        cfg.general_profile_idc,
        cfg.general_level_idc,
        cfg.bit_depth_luma,
        cfg.nalu_length_size,
        cfg.vps.len(),
        vps_bytes,
        cfg.sps.len(),
        sps_bytes,
        cfg.pps.len(),
        pps_bytes,
        cfg.has_parameter_sets()
    )
}

/// Runs `mov-provider <file.mov> [cx]`: benchmarks `MovThumbnailProvider` in-process via COM.
///
/// Mirrors File Explorer's exact activation path (`SHCreateStreamOnFileW` -> `DllGetClassObject`
/// -> `CreateInstance` -> `IInitializeWithStream::Initialize` -> `IThumbnailProvider::GetThumbnail`),
/// inspects the returned GDI `HBITMAP` via `GetObjectW`, frees it via `DeleteObject`, and asserts
/// zero COM leaks (`DllCanUnloadNow() == S_OK`).
///
/// # Arguments
/// - `args`: Expected `[mov_path]` or `[mov_path, cx]` (default `cx = 256` px).
///
/// # Errors
/// Returns an error on invalid arguments, COM/Media Foundation failures, invalid `HBITMAP`,
/// or a non-zero COM object count after scope teardown.
fn cmd_mov_provider(args: &[String]) -> Result<(), String> {
    use windows::Win32::Foundation::S_OK;
    use windows::Win32::Graphics::Gdi::{BITMAP, DeleteObject, GetObjectW, HBITMAP};
    use windows::Win32::System::Com::{IClassFactory, STGM_READ};
    use windows::Win32::UI::Shell::PropertiesSystem::IInitializeWithStream;
    use windows::Win32::UI::Shell::{IThumbnailProvider, SHCreateStreamOnFileW, WTS_ALPHATYPE};
    use windows::core::{HSTRING, Interface};

    let Some(input) = args.first() else {
        return Err("usage: cli-harness mov-provider <file.mov> [cx]".to_string());
    };
    let cx: u32 = match args.get(1) {
        Some(raw) => raw
            .parse::<u32>()
            .map_err(|e| format!("invalid cx '{raw}': {e}"))?,
        None => 256,
    };

    let wide_path = HSTRING::from(input.as_str());
    // SAFETY: Opens a zero-copy read-only COM `IStream` identical to what File Explorer passes.
    let stream = unsafe { SHCreateStreamOnFileW(&wide_path, STGM_READ.0) }
        .map_err(|e| format!("SHCreateStreamOnFileW('{input}') failed: {e}"))?;

    {
        let t0 = Instant::now();
        let mut raw_factory: *mut c_void = ptr::null_mut();
        // SAFETY: Valid pointers for `CLSID_MOV_THUMB` and `IClassFactory::IID`.
        let hr = unsafe {
            iphone_media_ext::get_class_object(
                &iphone_media_ext::CLSID_MOV_THUMB,
                &IClassFactory::IID,
                &mut raw_factory,
            )
        };
        if hr != S_OK || raw_factory.is_null() {
            return Err(format!(
                "DllGetClassObject(CLSID_MOV_THUMB) failed: 0x{:08X}",
                hr.0 as u32
            ));
        }
        // SAFETY: Owned COM reference returned by `get_class_object`.
        let factory = unsafe { IClassFactory::from_raw(raw_factory) };
        let init: IInitializeWithStream = unsafe { factory.CreateInstance(None) }
            .map_err(|e| format!("CreateInstance(IInitializeWithStream) failed: {e}"))?;
        unsafe { init.Initialize(&stream, 0) }
            .map_err(|e| format!("IInitializeWithStream::Initialize failed: {e}"))?;

        let provider: IThumbnailProvider = init
            .cast()
            .map_err(|e| format!("QueryInterface(IThumbnailProvider) failed: {e}"))?;
        let mut hbmp = HBITMAP::default();
        let mut alpha = WTS_ALPHATYPE::default();
        unsafe { provider.GetThumbnail(cx, &mut hbmp, &mut alpha) }
            .map_err(|e| format!("IThumbnailProvider::GetThumbnail({cx}) failed: {e}"))?;
        let elapsed = t0.elapsed();

        if hbmp.is_invalid() {
            return Err("GetThumbnail returned an invalid HBITMAP".to_string());
        }

        let mut bm = BITMAP::default();
        // SAFETY: Queries dimensions of the returned GDI HBITMAP and then frees it.
        let got = unsafe {
            GetObjectW(
                hbmp.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            )
        };
        // SAFETY: Releases the caller-owned HBITMAP returned by `GetThumbnail`.
        unsafe {
            let _ = DeleteObject(hbmp.into());
        }
        if got == 0 {
            return Err("GetObjectW failed on returned HBITMAP".to_string());
        }

        println!(
            "MovThumbnailProvider  : '{input}' cx={cx} -> HBITMAP {}x{} ({}bpp, alpha={}) in {:.2?}",
            bm.bmWidth, bm.bmHeight, bm.bmBitsPixel, alpha.0, elapsed
        );
    }

    let unload_hr = iphone_media_ext::can_unload_now();
    let active = iphone_media_ext::active_object_count();
    if unload_hr != S_OK || active != 0 {
        return Err(format!(
            "COM leak detected: DllCanUnloadNow=0x{:08X}, active_object_count={active}",
            unload_hr.0 as u32
        ));
    }
    println!("COM lifetime          : DllCanUnloadNow() == S_OK (active_object_count=0)");
    Ok(())
}

/// Runs `thumb-provider <file.heic> [cx]`: benchmarks `HeicThumbnailProvider` in-process via COM.
///
/// Feeds the `.heic` bytes through an in-memory COM `IStream`, activates `CLSID_HEIC_THUMB`
/// via `iphone_media_ext::get_class_object`, verifies the returned GDI `HBITMAP` dimensions,
/// frees the handle, and checks `DllCanUnloadNow() == S_OK` for COM leaks.
///
/// # Arguments
/// - `args`: Expected `[heic_path]` or `[heic_path, cx]` (default `cx = 256` px).
///
/// # Errors
/// Returns an error on invalid arguments, file read failures, COM failures, invalid `HBITMAP`,
/// or leaked COM objects.
fn cmd_thumb_provider(args: &[String]) -> Result<(), String> {
    use windows::Win32::Foundation::S_OK;
    use windows::Win32::Graphics::Gdi::{BITMAP, DeleteObject, GetObjectW, HBITMAP};
    use windows::Win32::System::Com::IClassFactory;
    use windows::Win32::UI::Shell::PropertiesSystem::IInitializeWithStream;
    use windows::Win32::UI::Shell::{IThumbnailProvider, WTS_ALPHATYPE};
    use windows::core::Interface;

    let Some(input) = args.first() else {
        return Err("usage: cli-harness thumb-provider <file.heic> [cx]".to_string());
    };
    let cx: u32 = match args.get(1) {
        Some(raw) => raw
            .parse::<u32>()
            .map_err(|e| format!("invalid cx '{raw}': {e}"))?,
        None => 256,
    };

    let bytes = std::fs::read(input).map_err(|err| format!("failed to read '{input}': {err}"))?;
    let stream = make_memory_istream(&bytes)?;

    {
        let t0 = Instant::now();
        let mut raw_factory: *mut c_void = ptr::null_mut();
        // SAFETY: Valid pointers for `CLSID_HEIC_THUMB` and `IClassFactory::IID`.
        let hr = unsafe {
            iphone_media_ext::get_class_object(
                &iphone_media_ext::CLSID_HEIC_THUMB,
                &IClassFactory::IID,
                &mut raw_factory,
            )
        };
        if hr != S_OK || raw_factory.is_null() {
            return Err(format!("DllGetClassObject(CLSID_HEIC_THUMB) failed: 0x{:08X}", hr.0 as u32));
        }
        // SAFETY: Owned COM reference returned by `get_class_object`.
        let factory = unsafe { IClassFactory::from_raw(raw_factory) };
        let init: IInitializeWithStream = unsafe { factory.CreateInstance(None) }
            .map_err(|e| format!("CreateInstance(IInitializeWithStream) failed: {e}"))?;
        unsafe { init.Initialize(&stream, 0) }
            .map_err(|e| format!("IInitializeWithStream::Initialize failed: {e}"))?;

        let provider: IThumbnailProvider = init
            .cast()
            .map_err(|e| format!("QueryInterface(IThumbnailProvider) failed: {e}"))?;
        let mut hbmp = HBITMAP::default();
        let mut alpha = WTS_ALPHATYPE::default();
        unsafe { provider.GetThumbnail(cx, &mut hbmp, &mut alpha) }
            .map_err(|e| format!("IThumbnailProvider::GetThumbnail({cx}) failed: {e}"))?;
        let elapsed = t0.elapsed();

        if hbmp.is_invalid() {
            return Err("GetThumbnail returned an invalid HBITMAP".to_string());
        }

        let mut bm = BITMAP::default();
        // SAFETY: Queries dimensions of the returned GDI HBITMAP and then frees it.
        let got = unsafe {
            GetObjectW(
                hbmp.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            )
        };
        unsafe {
            let _ = DeleteObject(hbmp.into());
        }
        if got == 0 {
            return Err("GetObjectW failed on returned HBITMAP".to_string());
        }

        println!(
            "HeicThumbnailProvider : '{input}' cx={cx} -> HBITMAP {}x{} ({}bpp, alpha={}) in {:.2?}",
            bm.bmWidth, bm.bmHeight, bm.bmBitsPixel, alpha.0, elapsed
        );
    }

    let unload_hr = iphone_media_ext::can_unload_now();
    let active = iphone_media_ext::active_object_count();
    if unload_hr != S_OK || active != 0 {
        return Err(format!(
            "COM leak detected: DllCanUnloadNow=0x{:08X}, active_object_count={active}",
            unload_hr.0 as u32
        ));
    }
    println!("COM lifetime          : DllCanUnloadNow() == S_OK (active_object_count=0)");
    Ok(())
}

/// Runs `wic-discover <file.heic> <out.png>`: tests real Windows WIC codec discovery and PNG re-encoding.
///
/// Initializes a COM multithreaded apartment (`CoInitializeEx`), compares Microsoft's built-in
/// HEIF decoder against our registered `CLSID_HEIC_WIC`, lets `IWICImagingFactory::CreateDecoderFromFilename`
/// select and activate our installed DLL from the Windows Registry, and pipes frame `0` directly
/// into Microsoft's built-in WIC PNG encoder.
///
/// # Arguments
/// - `args`: Expected `[heic_path, out_png_path]`.
///
/// # Errors
/// Returns an error if COM initialization fails, the codec is not registered (`scripts/install.ps1`),
/// or any WIC decode/encode step returns a failing `HRESULT`.
fn cmd_wic_discover(args: &[String]) -> Result<(), String> {
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_ContainerFormatPng, IWICBitmapEncoder, IWICBitmapFrameEncode,
        IWICImagingFactory, WICBitmapEncoderNoCache, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::core::PCWSTR;

    let (Some(input), Some(output)) = (args.first(), args.get(1)) else {
        return Err("usage: cli-harness wic-discover <file.heic> <out.png>".to_string());
    };

    // Initialize COM apartment for WIC discovery.
    // SAFETY: Balanced with `CoUninitialize` below if `S_OK`/`S_FALSE`.
    let co_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let should_uninit = co_hr == S_OK || co_hr == S_FALSE;
    if !should_uninit && co_hr != RPC_E_CHANGED_MODE {
        return Err(format!("CoInitializeEx failed: 0x{:08X}", co_hr.0 as u32));
    }

    let result = (|| -> Result<(), String> {
        let in_abs = std::fs::canonicalize(input)
            .map_err(|err| format!("failed to resolve '{input}': {err}"))?;
        let in_str = strip_verbatim_prefix(&in_abs);
        let in_wide = to_wide_nul(&in_str);
        let out_wide = to_wide_nul(output);

        // SAFETY: Instantiates Windows' built-in WIC Imaging Factory.
        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(|err| format!("CoCreateInstance(WICImagingFactory) failed: {err}"))?;

        // Diagnostic: check how WIC sees our registered decoder vs Microsoft's built-in HEIF decoder.
        let heif_clsid = windows::core::GUID::from_u128(0xE9A4_A80A_44FE_4DE4_8971_7150_B10A_5199);
        let probe_bytes =
            std::fs::read(input).map_err(|e| format!("failed to read '{input}': {e}"))?;
        let probe_stream = make_memory_istream(&probe_bytes)?;
        for (label, clsid) in [
            ("Microsoft HEIF", heif_clsid),
            ("Terasyn HEIC  ", iphone_media_ext::CLSID_HEIC_WIC),
        ] {
            match unsafe { factory.CreateComponentInfo(&clsid) } {
                Ok(comp) => {
                    use windows::Win32::Graphics::Imaging::IWICBitmapDecoderInfo;
                    use windows::core::Interface;
                    if let Ok(info) = comp.cast::<IWICBitmapDecoderInfo>() {
                        let matched = unsafe { info.MatchesPattern(&probe_stream) }
                            .map(|b| b.as_bool())
                            .unwrap_or(false);
                        let caps = unsafe { info.CreateInstance() }
                            .and_then(|d| unsafe { d.QueryCapability(&probe_stream) })
                            .map(|c| format!("0x{c:08X}"))
                            .unwrap_or_else(|e| format!("ERR({e})"));
                        println!("Probe [{label}] : MatchesPattern={matched}  QueryCapability={caps}");
                    }
                }
                Err(e) => println!("Probe [{label}] : CreateComponentInfo failed: {e}"),
            }
        }

        let t0 = Instant::now();
        // SAFETY: Let Windows WIC discover and activate our registered COM DLL from filename + magic bytes.
        let decoder = unsafe {
            factory.CreateDecoderFromFilename(
                PCWSTR(in_wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
        }
        .map_err(|err| {
            format!(
                "IWICImagingFactory::CreateDecoderFromFilename failed (is scripts/install.ps1 installed?): {err}"
            )
        })?;

        // Inspect discovered codec metadata via GetDecoderInfo().
        // SAFETY: Standard WIC component info query.
        let info = unsafe { decoder.GetDecoderInfo() }
            .map_err(|err| format!("GetDecoderInfo failed: {err}"))?;
        let friendly = read_wic_string(|buf, out| unsafe { info.GetFriendlyName(buf, out) });
        let author = read_wic_string(|buf, out| unsafe { info.GetAuthor(buf, out) });
        let clsid = unsafe { info.GetCLSID() }.map_err(|err| format!("GetCLSID failed: {err}"))?;
        println!("WIC Discovered  : '{friendly}' by '{author}' (CLSID={clsid:?})");

        // SAFETY: Fetch frame 0 and read its dimensions.
        let frame = unsafe { decoder.GetFrame(0) }
            .map_err(|err| format!("GetFrame(0) failed: {err}"))?;
        let (mut w, mut h) = (0u32, 0u32);
        unsafe { frame.GetSize(&mut w, &mut h) }
            .map_err(|err| format!("GetSize failed: {err}"))?;

        // Encode decoded frame to PNG using Microsoft's built-in WIC PNG encoder.
        // SAFETY: Standard WIC stream + PNG encoder sequence.
        let out_stream = unsafe { factory.CreateStream() }
            .map_err(|err| format!("CreateStream failed: {err}"))?;
        unsafe { out_stream.InitializeFromFilename(PCWSTR(out_wide.as_ptr()), GENERIC_WRITE.0) }
            .map_err(|err| format!("InitializeFromFilename('{output}') failed: {err}"))?;

        let encoder: IWICBitmapEncoder =
            unsafe { factory.CreateEncoder(&GUID_ContainerFormatPng, ptr::null()) }
                .map_err(|err| format!("CreateEncoder(PNG) failed: {err}"))?;
        unsafe { encoder.Initialize(&out_stream, WICBitmapEncoderNoCache) }
            .map_err(|err| format!("encoder.Initialize failed: {err}"))?;

        let mut frame_encode: Option<IWICBitmapFrameEncode> = None;
        unsafe { encoder.CreateNewFrame(&mut frame_encode, ptr::null_mut()) }
            .map_err(|err| format!("encoder.CreateNewFrame failed: {err}"))?;
        let frame_encode = frame_encode.ok_or("CreateNewFrame returned null")?;
        unsafe { frame_encode.Initialize(None) }
            .map_err(|err| format!("frame_encode.Initialize failed: {err}"))?;
        unsafe { frame_encode.WriteSource(&frame, ptr::null()) }
            .map_err(|err| format!("frame_encode.WriteSource failed: {err}"))?;
        unsafe { frame_encode.Commit() }
            .map_err(|err| format!("frame_encode.Commit failed: {err}"))?;
        unsafe { encoder.Commit() }.map_err(|err| format!("encoder.Commit failed: {err}"))?;

        println!(
            "WIC PNG Encode  : wrote '{output}' ({w}x{h}) via Microsoft WIC PNG encoder in {:.2?}",
            t0.elapsed()
        );
        Ok(())
    })();

    if should_uninit {
        // SAFETY: Paired 1-for-1 with `CoInitializeEx`.
        unsafe {
            CoUninitialize();
        }
    }
    result
}

/// Runs `harden-test`: executes hostile-input, bounds-safety, and COM-leak verification checks.
///
/// Exercises `HeicWicDecoder` against:
/// 1. A 0-byte stream (`QueryCapability == 0`, `Initialize` fails cleanly)
/// 2. A truncated 512-byte HEIC sample (`WINCODEC_ERR_BADIMAGE`)
/// 3. A renamed `.txt` file (`QueryCapability == 0`, `Initialize` fails cleanly)
/// 4. A synthetic `20000x20000` decompression-bomb HEIC (`CopyPixels -> E_OUTOFMEMORY` without OOM)
/// 5. Real portrait/landscape HEIC thumbnail + frame cycles (when present in `test_assets/`)
/// 6. Final `DllCanUnloadNow() == S_OK` and `active_object_count() == 0` check
///
/// # Errors
/// Returns an error if any hardening case deviates from its expected `HRESULT` or leaks COM objects.
fn cmd_harden_test() -> Result<(), String> {
    use windows::Win32::Foundation::{E_OUTOFMEMORY, S_OK, WINCODEC_ERR_BADIMAGE};
    use windows::Win32::Graphics::Imaging::{IWICBitmapDecoder, WICDecodeMetadataCacheOnDemand};
    use windows::Win32::System::Com::IClassFactory;
    use windows::core::Interface;

    /// Instantiates a fresh `HeicWicDecoder` in-process through `get_class_object` and `IClassFactory`.
    fn new_decoder() -> Result<IWICBitmapDecoder, String> {
        let mut raw_factory: *mut c_void = ptr::null_mut();
        // SAFETY: Valid pointers for `CLSID_HEIC_WIC` and `IClassFactory::IID`.
        let hr = unsafe {
            iphone_media_ext::get_class_object(
                &iphone_media_ext::CLSID_HEIC_WIC,
                &IClassFactory::IID,
                &mut raw_factory,
            )
        };
        if hr != S_OK || raw_factory.is_null() {
            return Err(format!("DllGetClassObject failed: 0x{:08X}", hr.0 as u32));
        }
        // SAFETY: Owned COM reference returned by `get_class_object`.
        let factory = unsafe { IClassFactory::from_raw(raw_factory) };
        // SAFETY: Standard COM `CreateInstance`.
        unsafe { factory.CreateInstance(None) }
            .map_err(|err| format!("CreateInstance failed: {err}"))
    }

    // Case 1: 0-byte file
    {
        let dec = new_decoder()?;
        let stream = make_memory_istream(&[])?;
        let caps = unsafe { dec.QueryCapability(&stream) }
            .map_err(|e| format!("0-byte QueryCapability errored: {e}"))?;
        if caps != 0 {
            return Err(format!("expected caps=0 for 0-byte file, got 0x{caps:08X}"));
        }
        let init_res = unsafe { dec.Initialize(&stream, WICDecodeMetadataCacheOnDemand) };
        if init_res.is_ok() {
            return Err("0-byte file unexpectedly succeeded in Initialize".to_string());
        }
        println!("[PASS] 0-byte file        : caps=0x0, Initialize cleanly rejected");
    }

    // Case 2: Truncated 512-byte HEIC
    if Path::new("test_assets/truncated.heic").exists() {
        let data = std::fs::read("test_assets/truncated.heic")
            .map_err(|e| format!("read truncated.heic: {e}"))?;
        let dec = new_decoder()?;
        let stream = make_memory_istream(&data)?;
        let caps = unsafe { dec.QueryCapability(&stream) }
            .map_err(|e| format!("truncated QueryCapability errored: {e}"))?;
        if caps != 0 {
            return Err(format!("expected caps=0 for truncated.heic, got 0x{caps:08X}"));
        }
        match unsafe { dec.Initialize(&stream, WICDecodeMetadataCacheOnDemand) } {
            Err(err) if err.code() == WINCODEC_ERR_BADIMAGE => {}
            other => {
                return Err(format!(
                    "expected WINCODEC_ERR_BADIMAGE for truncated.heic, got {other:?}"
                ));
            }
        }
        println!("[PASS] truncated.heic     : caps=0x0, Initialize -> WINCODEC_ERR_BADIMAGE");
    }

    // Case 3: Renamed .txt file
    {
        let txt = b"This is a plain text document renamed to photo.heic!\r\n";
        let dec = new_decoder()?;
        let stream = make_memory_istream(txt)?;
        let caps = unsafe { dec.QueryCapability(&stream) }
            .map_err(|e| format!("txt QueryCapability errored: {e}"))?;
        if caps != 0 {
            return Err(format!("expected caps=0 for renamed .txt, got 0x{caps:08X}"));
        }
        if unsafe { dec.Initialize(&stream, WICDecodeMetadataCacheOnDemand) }.is_ok() {
            return Err("renamed .txt unexpectedly succeeded in Initialize".to_string());
        }
        println!("[PASS] renamed .txt       : caps=0x0, Initialize cleanly rejected");
    }

    // Case 4: Hostile oversized 20000x20000 synthetic HEIC (must fail E_OUTOFMEMORY without OOM)
    {
        let oversized = build_oversized_synthetic_heic(20_000, 20_000);
        let dec = new_decoder()?;
        let stream = make_memory_istream(&oversized)?;
        unsafe { dec.Initialize(&stream, WICDecodeMetadataCacheOnDemand) }
            .map_err(|e| format!("oversized Initialize failed unexpectedly: {e}"))?;
        let frame = unsafe { dec.GetFrame(0) }
            .map_err(|e| format!("oversized GetFrame(0) failed unexpectedly: {e}"))?;
        let mut dummy = [0u8; 4];
        match unsafe { frame.CopyPixels(ptr::null(), 80_000, &mut dummy) } {
            Err(err) if err.code() == E_OUTOFMEMORY => {}
            other => {
                return Err(format!(
                    "expected E_OUTOFMEMORY for 20000x20000 HEIC, got {other:?}"
                ));
            }
        }
        println!("[PASS] 20000x20000 HEIC   : CopyPixels rejected with E_OUTOFMEMORY (no OOM)");
    }

    // Case 5: Real HEIC thumbnail + full frame cycle
    for sample in ["test_assets/portrait.heic", "test_assets/landscape.heic"] {
        if Path::new(sample).exists() {
            let data = std::fs::read(sample).map_err(|e| format!("read {sample}: {e}"))?;
            let dec = new_decoder()?;
            let stream = make_memory_istream(&data)?;
            unsafe { dec.Initialize(&stream, WICDecodeMetadataCacheOnDemand) }
                .map_err(|e| format!("{sample} Initialize failed: {e}"))?;
            let thumb = unsafe { dec.GetThumbnail() }
                .map_err(|e| format!("{sample} GetThumbnail failed: {e}"))?;
            let (mut tw, mut th) = (0u32, 0u32);
            unsafe { thumb.GetSize(&mut tw, &mut th) }
                .map_err(|e| format!("{sample} thumb.GetSize failed: {e}"))?;
            let frame = unsafe { dec.GetFrame(0) }
                .map_err(|e| format!("{sample} GetFrame(0) failed: {e}"))?;
            let (mut fw, mut fh) = (0u32, 0u32);
            unsafe { frame.GetSize(&mut fw, &mut fh) }
                .map_err(|e| format!("{sample} frame.GetSize failed: {e}"))?;
            println!("[PASS] {sample:<25} : thumb={tw}x{th}, frame={fw}x{fh}");
        }
    }

    // Final COM refcount check: OBJECT_COUNT must return to 0!
    let unload_hr = iphone_media_ext::can_unload_now();
    let active = iphone_media_ext::active_object_count();
    if unload_hr != S_OK || active != 0 {
        return Err(format!(
            "COM leak after hardening suite: DllCanUnloadNow=0x{:08X}, active_object_count={active}",
            unload_hr.0 as u32
        ));
    }
    println!("[PASS] COM lifecycle      : DllCanUnloadNow() == S_OK (active_object_count=0)");
    Ok(())
}

/// Wraps an in-memory byte slice in a Win32 COM `IStream` backed by an auto-freed `HGLOBAL`.
///
/// Allocates movable global memory (`GlobalAlloc`), copies `data`, transfers ownership to
/// `CreateStreamOnHGlobal(..., true)` (`fDeleteOnRelease = true`), and sets exact logical
/// stream size via `IStream::SetSize` (necessary when `data` is empty because `GlobalAlloc`
/// allocates at least 1 byte).
///
/// # Arguments
/// - `data`: Raw bytes to expose through the returned COM `IStream`.
///
/// # Returns
/// An owned COM `IStream` positioned at offset `0`.
///
/// # Errors
/// Returns an error if `GlobalAlloc`, `GlobalLock`, `CreateStreamOnHGlobal`, or `SetSize` fails.
fn make_memory_istream(data: &[u8]) -> Result<windows::Win32::System::Com::IStream, String> {
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};

    // SAFETY: Allocates movable HGLOBAL, copies `data`, transfers ownership to `CreateStreamOnHGlobal`.
    unsafe {
        let hglobal = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1))
            .map_err(|err| format!("GlobalAlloc failed: {err}"))?;
        if !data.is_empty() {
            let dst = GlobalLock(hglobal).cast::<u8>();
            if dst.is_null() {
                return Err("GlobalLock returned null".to_string());
            }
            ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
            let _ = GlobalUnlock(hglobal);
        }
        let stream = CreateStreamOnHGlobal(hglobal, true)
            .map_err(|err| format!("CreateStreamOnHGlobal failed: {err}"))?;
        stream
            .SetSize(data.len() as u64)
            .map_err(|err| format!("IStream::SetSize failed: {err}"))?;
        Ok(stream)
    }
}

/// Encodes a Rust UTF-8 string slice as a NUL-terminated UTF-16 `Vec<u16>` for Win32 `*W` APIs.
///
/// # Arguments
/// - `s`: Input UTF-8 string slice.
///
/// # Returns
/// UTF-16 code units terminated with a trailing `0u16` suitable for `PCWSTR`.
fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Strips Windows' `\\?\` verbatim path prefix added by `std::fs::canonicalize`.
///
/// Some Windows Imaging Component APIs reject extended-length verbatim prefixes on normal
/// paths, so we normalize the canonicalized path before converting it to UTF-16.
///
/// # Arguments
/// - `path`: Canonicalized filesystem path.
///
/// # Returns
/// Path string without a leading `\\?\` prefix.
fn strip_verbatim_prefix(path: &Path) -> String {
    let s = path.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

/// Calls a WIC UTF-16 string getter (`GetFriendlyName`, `GetAuthor`, etc.) into a stack buffer.
///
/// # Arguments
/// - `f`: Closure invoking a WIC component-info getter taking `(&mut [u16], *mut u32)`.
///
/// # Returns
/// The decoded UTF-8 `String` (trimmed at the first NUL), or `"<unknown>"` on error.
fn read_wic_string<F>(f: F) -> String
where
    F: Fn(&mut [u16], *mut u32) -> windows::core::Result<()>,
{
    let mut buf = [0u16; 256];
    let mut written: u32 = 0;
    if f(&mut buf, &mut written).is_err() {
        return "<unknown>".to_string();
    }
    let len = (written as usize).min(buf.len());
    let slice = &buf[..len];
    let trimmed = slice
        .iter()
        .position(|&c| c == 0)
        .map_or(slice, |nul| &slice[..nul]);
    String::from_utf16_lossy(trimmed)
}

/// Synthesizes a minimal valid ISO-BMFF HEIC byte buffer claiming arbitrary `width x height` in `ispe`.
///
/// Used by `harden-test` to construct a tiny (~200-byte) `20000x20000` decompression-bomb
/// payload with a valid `ftyp`/`meta`/`iloc`/`mdat` structure so we can verify `E_OUTOFMEMORY`
/// rejection before any large allocation occurs.
///
/// # Arguments
/// - `width`: Synthetic coded width written to the `ispe` box in pixels.
/// - `height`: Synthetic coded height written to the `ispe` box in pixels.
///
/// # Returns
/// Complete in-memory `.heic` byte vector.
fn build_oversized_synthetic_heic(width: u32, height: u32) -> Vec<u8> {
    /// Wraps `payload` in an 8-byte ISO-BMFF box header (`size` + 4-byte `fourcc`).
    fn mk_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }
    /// Wraps `body` in an ISO-BMFF `FullBox` (`version` + 3 zero flag bytes) inside `mk_box`.
    fn mk_full(fourcc: &[u8; 4], ver: u8, body: &[u8]) -> Vec<u8> {
        let mut payload = Vec::with_capacity(4 + body.len());
        payload.extend_from_slice(&[ver, 0, 0, 0]);
        payload.extend_from_slice(body);
        mk_box(fourcc, &payload)
    }

    let ftyp = mk_box(b"ftyp", b"heic\x00\x00\x00\x00mif1heic");
    let hdlr = mk_full(b"hdlr", 0, b"\x00\x00\x00\x00pict\x00\x00\x00\x00");
    let pitm = mk_full(b"pitm", 0, &1u16.to_be_bytes());
    let infe = mk_full(b"infe", 2, b"\x00\x01\x00\x00hvc1\x00");
    let mut iinf_body = Vec::new();
    iinf_body.extend_from_slice(&1u16.to_be_bytes());
    iinf_body.extend_from_slice(&infe);
    let iinf = mk_full(b"iinf", 0, &iinf_body);

    let mut ispe_body = Vec::new();
    ispe_body.extend_from_slice(&width.to_be_bytes());
    ispe_body.extend_from_slice(&height.to_be_bytes());
    let ispe = mk_full(b"ispe", 0, &ispe_body);
    let ipco = mk_box(b"ipco", &ispe);
    let mut ipma_body = Vec::new();
    ipma_body.extend_from_slice(&1u32.to_be_bytes());
    ipma_body.extend_from_slice(&1u16.to_be_bytes());
    ipma_body.push(1);
    ipma_body.push(1);
    let ipma = mk_full(b"ipma", 0, &ipma_body);
    let mut iprp_body = Vec::new();
    iprp_body.extend_from_slice(&ipco);
    iprp_body.extend_from_slice(&ipma);
    let iprp = mk_box(b"iprp", &iprp_body);

    let mk_iloc = |mdat_off: u32| -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&[0x44, 0x00]);
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes());
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&mdat_off.to_be_bytes());
        b.extend_from_slice(&4u32.to_be_bytes());
        mk_full(b"iloc", 1, &b)
    };
    let dummy_iloc = mk_iloc(0);
    let meta_len = 12 + hdlr.len() + pitm.len() + iinf.len() + iprp.len() + dummy_iloc.len();
    let mdat_off = (ftyp.len() + meta_len + 8) as u32;
    let iloc = mk_iloc(mdat_off);

    let mut meta_body = Vec::new();
    meta_body.extend_from_slice(&hdlr);
    meta_body.extend_from_slice(&pitm);
    meta_body.extend_from_slice(&iinf);
    meta_body.extend_from_slice(&iprp);
    meta_body.extend_from_slice(&iloc);
    let meta = mk_full(b"meta", 0, &meta_body);
    let mdat = mk_box(b"mdat", b"DATA");

    let mut out = Vec::new();
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&meta);
    out.extend_from_slice(&mdat);
    out
}

/// Runs `wic-test <file.heic> <out_full.png> [out_strips.png]`: full in-process WIC verification.
///
/// Exercises `HeicWicDecoder` and `HeicWicFrame` directly via `get_class_object`:
/// 1. `QueryCapability` capability flags and stream-cursor restoration
/// 2. `Initialize`, `GetContainerFormat`, `GetFrameCount`, and fast `GetThumbnail`
/// 3. `GetFrame(0)` metadata (`GetSize`, `GetPixelFormat`, `GetResolution`)
/// 4. Full-frame `CopyPixels` vs 64px horizontal-strip `CopyPixels` (proving `OnceLock` caching
///    and byte-for-byte pixel equality)
/// 5. Undersized buffer rejection (`WINCODEC_ERR_INSUFFICIENTBUFFER`)
/// 6. PNG export and final `DllCanUnloadNow() == S_OK` leak check
///
/// # Arguments
/// - `args`: Expected `[heic_path, out_full_png]` or `[heic_path, out_full_png, out_strips_png]`.
///
/// # Errors
/// Returns an error if any COM/WIC contract check fails, full vs strip outputs differ,
/// PNG writing fails, or COM objects remain leaked.
fn cmd_wic_test(args: &[String]) -> Result<(), String> {
    use windows::Win32::Foundation::{S_OK, WINCODEC_ERR_INSUFFICIENTBUFFER};
    use windows::Win32::Graphics::Imaging::{
        GUID_WICPixelFormat32bppBGRA, IWICBitmapDecoder,
        WICBitmapDecoderCapabilityCanDecodeAllImages,
        WICBitmapDecoderCapabilityCanDecodeThumbnail, WICDecodeMetadataCacheOnDemand, WICRect,
    };
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::Win32::System::Com::{IClassFactory, IStream, STREAM_SEEK_CUR, STREAM_SEEK_SET};
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::core::Interface;

    let (Some(input), Some(out_full)) = (args.first(), args.get(1)) else {
        return Err(
            "usage: cli-harness wic-test <file.heic> <out_full.png> [out_strips.png]".to_string(),
        );
    };
    let out_strips = args.get(2);

    let bytes = std::fs::read(input).map_err(|err| format!("failed to read '{input}': {err}"))?;
    let stream = create_memory_istream(&bytes)?;

    // Helper using `GlobalAlloc` + `CreateStreamOnHGlobal` to build an in-memory COM `IStream`.
    fn create_memory_istream(data: &[u8]) -> Result<IStream, String> {
        // SAFETY: Allocates movable global memory, copies `data`, and hands ownership (`fDeleteOnRelease=true`)
        // to `CreateStreamOnHGlobal`.
        unsafe {
            let hglobal = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1))
                .map_err(|err| format!("GlobalAlloc failed: {err}"))?;
            if !data.is_empty() {
                let dst = GlobalLock(hglobal).cast::<u8>();
                if dst.is_null() {
                    return Err("GlobalLock returned null".to_string());
                }
                ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
                let _ = GlobalUnlock(hglobal);
            }
            let stream = CreateStreamOnHGlobal(hglobal, true)
                .map_err(|err| format!("CreateStreamOnHGlobal failed: {err}"))?;
            stream
                .SetSize(data.len() as u64)
                .map_err(|err| format!("IStream::SetSize failed: {err}"))?;
            Ok(stream)
        }
    }

    {
        // 1. Obtain IClassFactory via DllGetClassObject (`get_class_object`).
        let mut raw_factory: *mut c_void = ptr::null_mut();
        // SAFETY: Valid pointers for `CLSID_HEIC_WIC` and `IClassFactory::IID`.
        let hr = unsafe {
            iphone_media_ext::get_class_object(
                &iphone_media_ext::CLSID_HEIC_WIC,
                &IClassFactory::IID,
                &mut raw_factory,
            )
        };
        if hr != S_OK || raw_factory.is_null() {
            return Err(format!("DllGetClassObject failed: 0x{:08X}", hr.0 as u32));
        }
        // SAFETY: `get_class_object` returned an owned `IClassFactory` COM reference.
        let factory = unsafe { IClassFactory::from_raw(raw_factory) };

        // 2. Instantiate IWICBitmapDecoder.
        // SAFETY: Standard COM `CreateInstance` without aggregation.
        let decoder: IWICBitmapDecoder = unsafe { factory.CreateInstance(None) }
            .map_err(|err| format!("CreateInstance(IWICBitmapDecoder) failed: {err}"))?;

        // 3. Test QueryCapability and verify stream position is restored.
        let test_seek: i64 = 12.min(bytes.len() as i64);
        // SAFETY: Seeking stream to a non-zero offset before `QueryCapability`.
        unsafe { stream.Seek(test_seek, STREAM_SEEK_SET, None) }
            .map_err(|err| format!("IStream::Seek failed: {err}"))?;

        // SAFETY: Standard WIC `QueryCapability` probe.
        let caps = unsafe { decoder.QueryCapability(&stream) }
            .map_err(|err| format!("QueryCapability failed: {err}"))?;

        let mut pos_after: u64 = 0;
        // SAFETY: Querying current seek position without moving it.
        unsafe { stream.Seek(0, STREAM_SEEK_CUR, Some(&mut pos_after)) }
            .map_err(|err| format!("IStream::Seek(CUR) failed: {err}"))?;
        if pos_after != test_seek as u64 {
            return Err(format!(
                "QueryCapability did not restore stream position: expected {test_seek}, got {pos_after}"
            ));
        }

        let can_decode = (caps & (WICBitmapDecoderCapabilityCanDecodeAllImages.0 as u32)) != 0;
        let can_thumb = (caps & (WICBitmapDecoderCapabilityCanDecodeThumbnail.0 as u32)) != 0;
        println!(
            "QueryCapability : 0x{caps:08X} (can_decode={can_decode}, can_thumb={can_thumb}, stream_pos_restored=true)"
        );
        if !can_decode {
            return Err(format!(
                "QueryCapability reported '{input}' is not a decodable HEIC image (caps=0x{caps:08X})"
            ));
        }

        // 4. Initialize decoder and inspect container format & frame count.
        // SAFETY: Standard WIC `Initialize` call.
        unsafe { decoder.Initialize(&stream, WICDecodeMetadataCacheOnDemand) }
            .map_err(|err| format!("Initialize failed: {err}"))?;
        let container = unsafe { decoder.GetContainerFormat() }
            .map_err(|err| format!("GetContainerFormat failed: {err}"))?;
        let frame_count = unsafe { decoder.GetFrameCount() }
            .map_err(|err| format!("GetFrameCount failed: {err}"))?;
        println!(
            "Initialized     : frames={frame_count}  container_matches_heif={}",
            container == iphone_media_ext::GUID_CONTAINER_FORMAT_HEIF
        );

        // 5. Fast embedded thumbnail check via decoder.GetThumbnail().
        // SAFETY: Standard WIC `GetThumbnail` call.
        let thumb = unsafe { decoder.GetThumbnail() }
            .map_err(|err| format!("decoder.GetThumbnail failed: {err}"))?;
        let (mut tw, mut th) = (0u32, 0u32);
        unsafe { thumb.GetSize(&mut tw, &mut th) }
            .map_err(|err| format!("thumb.GetSize failed: {err}"))?;
        println!("GetThumbnail    : {tw}x{th} (32bppBGRA fast embedded path)");

        // 6. GetFrame(0) metadata checks (GetSize, GetPixelFormat, GetResolution).
        // SAFETY: Standard WIC `GetFrame(0)` call.
        let frame = unsafe { decoder.GetFrame(0) }
            .map_err(|err| format!("decoder.GetFrame(0) failed: {err}"))?;
        let (mut w, mut h) = (0u32, 0u32);
        unsafe { frame.GetSize(&mut w, &mut h) }
            .map_err(|err| format!("frame.GetSize failed: {err}"))?;
        let fmt = unsafe { frame.GetPixelFormat() }
            .map_err(|err| format!("frame.GetPixelFormat failed: {err}"))?;
        let (mut dpix, mut dpiy) = (0.0f64, 0.0f64);
        unsafe { frame.GetResolution(&mut dpix, &mut dpiy) }
            .map_err(|err| format!("frame.GetResolution failed: {err}"))?;
        if fmt != GUID_WICPixelFormat32bppBGRA {
            return Err("frame pixel format was not 32bppBGRA".to_string());
        }
        println!("GetFrame(0)     : {w}x{h}  32bppBGRA  dpi=({dpix}, {dpiy})");

        // 7a. Full-frame CopyPixels (triggers OnceLock full-grid decode once).
        let stride = w.checked_mul(4).ok_or("stride overflow")?;
        let buf_len = stride.checked_mul(h).ok_or("buffer size overflow")?;
        let mut full_pixels = vec![0u8; buf_len as usize];

        let t_full = Instant::now();
        // SAFETY: `full_pixels` is sized to `stride * h` bytes.
        unsafe { frame.CopyPixels(ptr::null(), stride, &mut full_pixels) }
            .map_err(|err| format!("frame.CopyPixels(full) failed: {err}"))?;
        let full_elapsed = t_full.elapsed();

        // 7b. 64-pixel horizontal strip CopyPixels (must hit OnceLock cache without re-decoding!).
        let mut strip_pixels = vec![0u8; buf_len as usize];
        let strip_h: u32 = 64;
        let mut strip_count = 0usize;
        let t_strips = Instant::now();
        let mut y: u32 = 0;
        while y < h {
            let cur_h = strip_h.min(h - y);
            let rect = WICRect {
                X: 0,
                Y: y as i32,
                Width: w as i32,
                Height: cur_h as i32,
            };
            let byte_start = (y as usize) * (stride as usize);
            let byte_end = byte_start + (cur_h as usize) * (stride as usize);
            // SAFETY: Sub-slice matches `cur_h * stride` bytes for `rect`.
            unsafe {
                frame.CopyPixels(&rect, stride, &mut strip_pixels[byte_start..byte_end])
            }
            .map_err(|err| format!("frame.CopyPixels(strip y={y}) failed: {err}"))?;
            y += cur_h;
            strip_count += 1;
        }
        let strips_elapsed = t_strips.elapsed();

        if full_pixels != strip_pixels {
            return Err(
                "MISMATCH: full-frame CopyPixels and 64px-strip CopyPixels differ!".to_string(),
            );
        }

        // 7c. Verify undersized buffer rejection (`WINCODEC_ERR_INSUFFICIENTBUFFER`).
        let mut tiny = [0u8; 4];
        // SAFETY: Deliberately undersized 4-byte buffer to verify bounds checking.
        let small_res = unsafe { frame.CopyPixels(ptr::null(), stride, &mut tiny) };
        match small_res {
            Err(err) if err.code() == WINCODEC_ERR_INSUFFICIENTBUFFER => {}
            other => {
                return Err(format!(
                    "expected WINCODEC_ERR_INSUFFICIENTBUFFER for 4-byte buffer, got {other:?}"
                ));
            }
        }

        println!(
            "CopyPixels      : full={full_elapsed:.2?}  {strip_count}x64px_strips={strips_elapsed:.2?}  byte_identical=true  short_buf_rejected=true"
        );

        let full_img = mf_decoder::BgraImage::try_new(w, h, full_pixels)
            .map_err(|err| format!("BgraImage validation failed: {err}"))?;
        write_bgra_png(Path::new(out_full), &full_img)?;
        println!("Wrote full PNG  : '{out_full}' ({w}x{h})");

        if let Some(strips_path) = out_strips {
            let strip_img = mf_decoder::BgraImage::try_new(w, h, strip_pixels)
                .map_err(|err| format!("BgraImage strip validation failed: {err}"))?;
            write_bgra_png(Path::new(strips_path), &strip_img)?;
            let a = std::fs::read(out_full).map_err(|e| format!("read '{out_full}': {e}"))?;
            let b = std::fs::read(strips_path).map_err(|e| format!("read '{strips_path}': {e}"))?;
            if a != b {
                return Err("PNG files differed between full and strip outputs!".to_string());
            }
            println!("Wrote strip PNG : '{strips_path}' (PNG bytes 100% identical)");
        }
    }

    // 8. Verify zero COM object/lock leaks.
    let unload_hr = iphone_media_ext::can_unload_now();
    let active = iphone_media_ext::active_object_count();
    if unload_hr != S_OK || active != 0 {
        return Err(format!(
            "COM leak detected: DllCanUnloadNow=0x{:08X}, active_object_count={active}",
            unload_hr.0 as u32
        ));
    }
    println!("COM lifetime    : DllCanUnloadNow() == S_OK (active_object_count=0)");
    Ok(())
}

/// Runs `heic-full <file.heic> <out.png>`: decodes and stitches the full-resolution HEIC image to PNG.
///
/// # Arguments
/// - `args`: Expected `[heic_path, out_png_path]`.
///
/// # Errors
/// Returns an error if opening the file, Media Foundation decoding, or PNG encoding fails.
fn cmd_heic_full(args: &[String]) -> Result<(), String> {
    let (Some(input), Some(output)) = (args.first(), args.get(1)) else {
        return Err("usage: cli-harness heic-full <file.heic> <out.png>".to_string());
    };

    let started = Instant::now();
    let file = File::open(input).map_err(|err| format!("failed to open '{input}': {err}"))?;
    let mut reader = BufReader::new(file);
    let image = mf_decoder::decode_heic_full(&mut reader)
        .map_err(|err| format!("failed to decode full image from '{input}': {err}"))?;
    let decode_elapsed = started.elapsed();

    write_bgra_png(Path::new(output), &image)?;
    println!(
        "Decoded full image from '{input}' -> '{output}' ({}x{}, {} BGRA bytes) in {:.2?}.",
        image.width(),
        image.height(),
        image.pixels().len(),
        decode_elapsed
    );
    Ok(())
}

/// Runs `heic-thumb <file.heic> <out.png>`: decodes the embedded HEIC `thmb` item to PNG.
///
/// # Arguments
/// - `args`: Expected `[heic_path, out_png_path]`.
///
/// # Errors
/// Returns an error if opening the file, decoding the thumbnail, or writing the PNG fails.
fn cmd_heic_thumb(args: &[String]) -> Result<(), String> {
    let (Some(input), Some(output)) = (args.first(), args.get(1)) else {
        return Err("usage: cli-harness heic-thumb <file.heic> <out.png>".to_string());
    };

    let file = File::open(input).map_err(|err| format!("failed to open '{input}': {err}"))?;
    let mut reader = BufReader::new(file);
    let image = mf_decoder::decode_heic_thumbnail(&mut reader)
        .map_err(|err| format!("failed to decode thumbnail from '{input}': {err}"))?;

    write_bgra_png(Path::new(output), &image)?;
    println!(
        "Decoded thumbnail from '{input}' -> '{output}' ({}x{}, {} BGRA bytes).",
        image.width(),
        image.height(),
        image.pixels().len()
    );
    Ok(())
}

/// Swizzles a Windows-native 32bpp `BgraImage` (BGRA) to RGBA and writes an 8-bit PNG file.
///
/// Keeps `mf_decoder::BgraImage` in Windows' native BGRA byte order while allowing visual
/// inspection of decoded outputs in standard PNG viewers.
///
/// # Arguments
/// - `path`: Destination `.png` file path (created or overwritten).
/// - `image`: Decoded 32bpp BGRA image buffer.
///
/// # Errors
/// Returns an error if creating the file or writing PNG headers/pixel data fails.
fn write_bgra_png(path: &Path, image: &mf_decoder::BgraImage) -> Result<(), String> {
    let file = File::create(path)
        .map_err(|err| format!("failed to create '{}': {err}", path.display()))?;
    let writer = BufWriter::new(file);

    let mut encoder = png::Encoder::new(writer, image.width(), image.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder
        .write_header()
        .map_err(|err| format!("failed to write PNG header: {err}"))?;

    // Convert BGRA -> RGBA for PNG output without changing BgraImage's native Windows layout.
    let mut rgba = Vec::with_capacity(image.pixels().len());
    let (bgra_pixels, _) = image.pixels().as_chunks::<4>();
    for &[b, g, r, a] in bgra_pixels {
        rgba.extend_from_slice(&[r, g, b, a]);
    }

    png_writer
        .write_image_data(&rgba)
        .map_err(|err| format!("failed to write PNG image data: {err}"))?;
    Ok(())
}

/// Runs `probe-mft`: verifies that Windows Media Foundation exposes an HEVC decoder MFT supporting NV12.
///
/// # Errors
/// Returns an error if no HEVC MFT is installed or NV12 output negotiation fails.
fn cmd_probe_mft() -> Result<(), String> {
    let report = mf_decoder::probe_hevc_mft(
        mf_decoder::DEFAULT_PROBE_WIDTH,
        mf_decoder::DEFAULT_PROBE_HEIGHT,
    )
    .map_err(|err| format!("HEVC MFT probe failed: {err}"))?;

    println!("HEVC MFT Probe : OK (S_OK)");
    println!("  Summary      : {report}");
    println!("  HEVC -> NV12 : {} registered", report.hevc_nv12_count);
    println!("  HEVC (any)   : {} registered", report.hevc_any_output_count);
    println!("  Activated    : {}", report.friendly_name);
    println!(
        "  Negotiated   : {} ({}x{}) + BEGIN_STREAMING -> clean shutdown",
        report.output_subtype, report.frame_width, report.frame_height
    );
    Ok(())
}

/// Runs `dump-annexb <file.heic> <out.h265> [--tile N]`: exports a raw Annex-B HEVC bitstream.
///
/// Extracts the embedded `thmb` item by default (or the primary item if non-grid, or grid
/// tile `N` when `--tile N` is passed), writes the Annex-B `.h265` file, and prints a table
/// of discovered HEVC NAL units (`VPS`, `SPS`, `PPS`, `IDR`, etc.).
///
/// # Arguments
/// - `args`: Expected `[heic_path, out_h265_path]` optionally followed by `["--tile", index]`.
///
/// # Errors
/// Returns an error on invalid arguments, missing thumbnail/grid, out-of-range tile index,
/// or parse/write failures.
fn cmd_dump_annexb(args: &[String]) -> Result<(), String> {
    let (Some(input), Some(output)) = (args.first(), args.get(1)) else {
        return Err("usage: cli-harness dump-annexb <file.heic> <out.h265> [--tile N]".to_string());
    };

    let tile_index: Option<usize> = match (args.get(2).map(String::as_str), args.get(3)) {
        (None, None) => None,
        (Some("--tile"), Some(raw)) => Some(
            raw.parse::<usize>()
                .map_err(|err| format!("invalid tile index '{raw}': {err}"))?,
        ),
        _ => {
            return Err(
                "usage: cli-harness dump-annexb <file.heic> <out.h265> [--tile N]".to_string(),
            );
        }
    };

    let file = File::open(input).map_err(|err| format!("failed to open '{input}': {err}"))?;
    let mut reader = BufReader::new(file);
    let parsed = heif_parser::parse_heic(&mut reader)
        .map_err(|err| format!("failed to parse '{input}': {err}"))?;

    let (label, item_id) = match tile_index {
        Some(idx) => {
            let grid = parsed
                .items
                .primary_grid
                .as_ref()
                .ok_or_else(|| "primary item is not a tile grid".to_string())?;
            let id = *grid
                .tile_item_ids
                .get(idx)
                .ok_or_else(|| {
                    format!(
                        "tile index {idx} out of range (0..{})",
                        grid.tile_item_ids.len()
                    )
                })?;
            (format!("tile[{idx}]"), id)
        }
        None => match parsed.items.thumbnail_item_id {
            Some(thumb_id) => ("thmb".to_string(), thumb_id),
            None if parsed.items.primary_grid.is_none() => {
                ("primary".to_string(), parsed.items.primary_item_id)
            }
            None => {
                return Err(
                    "no embedded thumbnail found; pass `--tile 0` to dump a grid tile".to_string(),
                );
            }
        },
    };

    let bitstream = parsed
        .extract_item_annex_b(&mut reader, item_id, heif_parser::MAX_HEVC_ITEM_BYTES)
        .map_err(|err| format!("failed to build Annex-B stream for item {item_id}: {err}"))?;

    std::fs::write(output, &bitstream)
        .map_err(|err| format!("failed to write '{output}': {err}"))?;

    let preview_len = bitstream.len().min(16);
    let preview_hex: Vec<String> = bitstream[..preview_len]
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    println!(
        "Wrote {} bytes ({label}, item_id={item_id}) to '{output}'.",
        bitstream.len()
    );
    println!("First {preview_len} bytes: {}", preview_hex.join(" "));

    let nalus = heif_parser::scan_annex_b_nalus(&bitstream);
    println!("Annex-B NALUs ({} total):", nalus.len());
    for nalu in &nalus {
        println!(
            "  offset={:<7}  type={:<2} ({:<10})  payload={} bytes",
            nalu.start_code_offset,
            nalu.nal_unit_type,
            heif_parser::hevc_nal_type_name(nalu.nal_unit_type),
            nalu.payload_len
        );
    }

    Ok(())
}

/// Formats an optional `heif_parser::ItemLocation` into a compact diagnostic range string.
///
/// # Arguments
/// - `loc`: Optional item location entry from the `iloc` box.
///
/// # Returns
/// `"none"` if absent, or `"file:[start..end (lenB), ...]"` / `"idat:[...]"`.
fn format_location(loc: Option<&heif_parser::ItemLocation>) -> String {
    let Some(loc) = loc else {
        return "none".to_string();
    };
    let method = match loc.method {
        heif_parser::ConstructionMethod::FileOffset => "file",
        heif_parser::ConstructionMethod::IdatOffset => "idat",
    };
    let ranges: Vec<String> = loc
        .extents
        .iter()
        .map(|e| format!("{}..{} ({}B)", e.offset, e.end(), e.length))
        .collect();
    format!("{method}:[{}]", ranges.join(", "))
}

/// Runs `inspect-mov <file.mov>`: prints QuickTime/MP4 video metadata and leading sample headers.
///
/// Uses `mf_decoder::inspect_mov_file` to inspect codec, HDR/SDR signaling, duration,
/// coded vs QuickTime-rotated display dimensions, color primaries/transfer/matrix/range,
/// sequence header bytes, and the first few demuxed samples.
///
/// # Arguments
/// - `args`: Expected `[mov_path]`.
///
/// # Errors
/// Returns an error if the argument is missing or Media Foundation inspection fails.
fn cmd_inspect_mov(args: &[String]) -> Result<(), String> {
    let Some(path) = args.first() else {
        return Err("usage: cli-harness inspect-mov <file.mov>".to_string());
    };

    let t0 = Instant::now();
    let meta = mf_decoder::inspect_mov_file(Path::new(path))
        .map_err(|err| format!("failed to inspect MOV '{path}': {err}"))?;
    let elapsed = t0.elapsed();

    let duration_str = meta
        .duration_secs()
        .map_or_else(|| "unknown".to_string(), |s| format!("{s:.2}s"));
    let hdr_tag = if meta.is_hdr() { "HDR" } else { "SDR" };

    println!("File            : {path} (inspected in {elapsed:.2?})");
    println!("Codec           : {}  ({hdr_tag})", meta.codec);
    println!("Duration        : {duration_str}");
    println!(
        "Dimensions      : coded={}x{}  rotation={}° CW  display={}x{}",
        meta.coded_width,
        meta.coded_height,
        meta.rotation_cw_degrees,
        meta.display_width,
        meta.display_height
    );
    println!(
        "Color Metadata  : primaries={}({})  transfer={}({})  matrix={}({})  range={}({})",
        meta.primaries_name(),
        meta.primaries,
        meta.transfer_name(),
        meta.transfer_function,
        meta.matrix_name(),
        meta.yuv_matrix,
        meta.range_name(),
        meta.nominal_range
    );
    if meta.sequence_header_len > 0 {
        let hex: Vec<String> = meta
            .sequence_header_head
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect();
        println!(
            "Seq Header      : {} bytes  head=[{}]",
            meta.sequence_header_len,
            hex.join(" ")
        );
    } else {
        println!("Seq Header      : none");
    }

    println!(
        "Leading Samples : {} probed",
        meta.first_samples.len()
    );
    for s in &meta.first_samples {
        let hex: Vec<String> = s.head_bytes.iter().map(|b| format!("{b:02X}")).collect();
        let pts_ms = (s.timestamp_100ns as f64) / 10_000.0;
        println!(
            "  sample[{}] pts={pts_ms:>7.2}ms  len={:>7}B  clean_point={:<5}  head=[{}]",
            s.index,
            s.byte_len,
            s.is_clean_point,
            hex.join(" ")
        );
    }
    Ok(())
}

/// Runs `mov-thumb <file.mov> <out.png> [cx]`: decodes a scaled upright `.MOV` keyframe to PNG.
///
/// # Arguments
/// - `args`: Expected `[mov_path, out_png_path]` or `[mov_path, out_png_path, cx]` (default `cx = 256` px).
///
/// # Errors
/// Returns an error on invalid arguments, Media Foundation decoding failure, or PNG write failure.
fn cmd_mov_thumb(args: &[String]) -> Result<(), String> {
    let (Some(input), Some(output)) = (args.first(), args.get(1)) else {
        return Err("usage: cli-harness mov-thumb <file.mov> <out.png> [cx]".to_string());
    };
    let cx = match args.get(2) {
        Some(raw) => raw
            .parse::<u32>()
            .map_err(|err| format!("invalid cx '{raw}': {err}"))?,
        None => 256,
    };

    let t0 = Instant::now();
    let img = mf_decoder::decode_mov_thumbnail_file(Path::new(input), cx)
        .map_err(|err| format!("failed to decode MOV thumbnail from '{input}': {err}"))?;
    let elapsed = t0.elapsed();

    write_bgra_png(Path::new(output), &img)?;
    println!(
        "Decoded MOV thumbnail from '{input}' -> '{output}' ({}x{}, {} BGRA bytes) in {elapsed:.2?}.",
        img.width(),
        img.height(),
        img.pixels().len()
    );
    Ok(())
}

/// Runs `make-truncated <input> <output> [bytes]`: creates a truncated prefix sample for hardening tests.
///
/// # Arguments
/// - `args`: Expected `[input_path, output_path]` or `[input_path, output_path, byte_limit]`
///   (default [`DEFAULT_TRUNCATE_BYTES`] = `512`).
///
/// # Errors
/// Returns an error on invalid arguments or file I/O failures.
fn cmd_make_truncated(args: &[String]) -> Result<(), String> {
    let (Some(input), Some(output)) = (args.first(), args.get(1)) else {
        return Err("usage: cli-harness make-truncated <input> <output> [bytes]".to_string());
    };

    let limit = match args.get(2) {
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|err| format!("invalid byte count '{raw}': {err}"))?,
        None => DEFAULT_TRUNCATE_BYTES,
    };

    let written = write_truncated_file(Path::new(input), Path::new(output), limit)
        .map_err(|err| format!("failed to write truncated sample: {err}"))?;
    println!("Wrote {written} bytes from '{input}' to '{output}'.");
    Ok(())
}

/// Copies at most `limit` leading bytes from `input` into a newly created `output` file.
///
/// # Arguments
/// - `input`: Source file path to read from.
/// - `output`: Destination file path to create/truncate.
/// - `limit`: Maximum number of bytes to copy.
///
/// # Returns
/// Exact number of bytes written (may be less than `limit` if `input` is shorter).
///
/// # Errors
/// Propagates any `std::io::Error` from opening, creating, copying, or flushing the files.
fn write_truncated_file(input: &Path, output: &Path, limit: u64) -> io::Result<u64> {
    let mut reader = File::open(input)?.take(limit);
    let mut writer = File::create(output)?;
    let copied = io::copy(&mut reader, &mut writer)?;
    writer.flush()?;
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_truncated_copies_exact_prefix() {
        let temp_dir = env::temp_dir();
        let src = temp_dir.join("heic_harness_test_src.bin");
        let dst = temp_dir.join("heic_harness_test_dst.bin");

        let payload = vec![0xABu8; 1024];
        std::fs::write(&src, &payload).unwrap();

        let written = write_truncated_file(&src, &dst, 512).unwrap();
        let actual = std::fs::read(&dst).unwrap();

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);

        assert_eq!(written, 512);
        assert_eq!(actual.len(), 512);
        assert!(actual.iter().all(|&b| b == 0xAB));
    }

    #[test]
    fn heif_error_type_is_reachable() {
        let err = heif_parser::HeifError::UnsupportedFormat("probe");
        assert!(err.to_string().contains("probe"));
    }
}
