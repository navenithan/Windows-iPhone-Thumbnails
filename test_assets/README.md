# Golden Test Corpus (`test_assets/`)

All `.heic`, `.mov`, `.png`, and `.h265` files in this folder are gitignored so personal iPhone captures never enter version control.

## Required Stage 0.2 Files

1. `portrait.heic` — Real portrait iPhone photo (tiled HEVC grid + `irot` rotation property + embedded `thmb`).
2. `landscape.heic` — Real landscape iPhone photo.
3. `truncated.heic` — First 512 bytes of `portrait.heic` (used to verify panic-free error handling on malformed/truncated inputs).

## Optional Stage 2.1 `.MOV` Samples

1. `sample_sdr.mov` — Real iPhone `.MOV` clip (e.g., an 8-bit SDR clip or rotated portrait clip).
2. `sample_hdr.mov` — Real newer iPhone `.MOV` clip (e.g., 10-bit HLG HDR / Dolby Vision, or one that previously looked washed-out/grainy in Explorer).

## Generating `truncated.heic`

Once `portrait.heic` is in this directory, run either command from the workspace root:

Using `cli-harness`:

```powershell
cargo run -p cli-harness -- make-truncated test_assets/portrait.heic test_assets/truncated.heic 512
```

Or directly in PowerShell:

```powershell
[IO.File]::WriteAllBytes("test_assets\truncated.heic", ([IO.File]::ReadAllBytes("test_assets\portrait.heic") | Select-Object -First 512))
```
