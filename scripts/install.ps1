#Requires -Version 5.1
<#
.SYNOPSIS
    Installs and registers Terasyn HEIC WIC Decoder (iphone_media_ext.dll).
.DESCRIPTION
    1. Copies target\release\iphone_media_ext.dll to C:\Program Files\TerasynMediaCodecs\
    2. Grants ALL APPLICATION PACKAGES (*S-1-15-2-1) Read & Execute so AppContainer
       apps (Windows Photos, Paint, dllhost.exe thumbnail surrogate) can load the DLL.
    3. Imports scripts\terasyn_heic_wic.reg (COM CLSID + WIC Bitmap Decoders Category).
    4. Notifies Windows Shell to refresh file associations. Pass -FlushThumbCache to
       also clear cached blank Explorer thumbnails and restart explorer.exe.
#>
[CmdletBinding()]
param(
    [switch]$FlushThumbCache
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Verify Administrator privileges
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Please run install.ps1 from an elevated (Administrator) PowerShell terminal."
    exit 1
}

$repoRoot   = Split-Path -Parent $PSScriptRoot
$sourceDll  = Join-Path $repoRoot "target\release\iphone_media_ext.dll"
$regFile    = Join-Path $PSScriptRoot "terasyn_heic_wic.reg"
$installDir = "C:\Program Files\TerasynMediaCodecs"
$targetDll  = Join-Path $installDir "iphone_media_ext.dll"
$mftDll     = Join-Path $installDir "terasyn_hevc_mft.dll"

if (-not (Test-Path -LiteralPath $sourceDll)) {
    Write-Error "Release DLL not found at '$sourceDll'. Run 'cargo build --release -p shell-ext' first."
    exit 1
}
if (-not (Test-Path -LiteralPath $regFile)) {
    Write-Error "Registry file not found at '$regFile'."
    exit 1
}
if (-not (Test-Path -LiteralPath $mftDll)) {
    Write-Warning "Note: '$mftDll' was not found. Make sure an HEVC MFT is registered before testing."
}

$explorerStopped = $false

try {
    if ($FlushThumbCache) {
        Write-Host "Stopping explorer.exe before updating DLL and flushing thumbnail cache..."
        Stop-Process -Name explorer -Force -ErrorAction SilentlyContinue
        $explorerStopped = $true
        Start-Sleep -Seconds 1
    }

    # Stop any COM surrogate (dllhost.exe) that currently has our DLL loaded so
    # Explorer reloads the new binary cleanly.
    $lockingSurrogates = Get-Process -Name dllhost, prevhost -ErrorAction SilentlyContinue | Where-Object {
        try {
            $_.Modules | Where-Object { $_.FileName -ieq $targetDll }
        } catch {
            $false
        }
    }
    foreach ($proc in $lockingSurrogates) {
        Write-Host "Stopping thumbnail surrogate '$($proc.ProcessName)' (PID $($proc.Id)) holding '$targetDll'..."
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    }
    if ($lockingSurrogates) {
        Start-Sleep -Milliseconds 500
    }

    if (-not (Test-Path -LiteralPath $installDir)) {
        Write-Host "Creating '$installDir'..."
        New-Item -ItemType Directory -Path $installDir -Force | Out-Null
    }

    # Clean up any previously renamed-aside DLL backups that are no longer locked.
    Get-ChildItem -LiteralPath $installDir -Filter "iphone_media_ext.dll.old.*" -ErrorAction SilentlyContinue |
        Remove-Item -Force -ErrorAction SilentlyContinue

    Write-Host "Copying '$sourceDll' -> '$targetDll'..."
    try {
        Copy-Item -LiteralPath $sourceDll -Destination $targetDll -Force
    } catch {
        # NTFS allows renaming a mapped DLL even when another process (e.g. Photos)
        # still holds it open; move it aside and place the fresh DLL cleanly.
        $backupDll = "$targetDll.old.$(Get-Date -Format 'yyyyMMddHHmmss')"
        Write-Warning "Target DLL is still locked by another process; moving old copy to '$backupDll'..."
        Move-Item -LiteralPath $targetDll -Destination $backupDll -Force
        Copy-Item -LiteralPath $sourceDll -Destination $targetDll -Force
    }

    Write-Host "Granting ALL APPLICATION PACKAGES (RX) ACL on '$installDir' and '$targetDll'..."
    & icacls $installDir /grant "*S-1-15-2-1:(OI)(CI)(RX)" | Out-Null
    if ($LASTEXITCODE -ne 0) {
        Write-Error "icacls failed on '$installDir' with exit code $LASTEXITCODE"
        exit $LASTEXITCODE
    }
    & icacls $targetDll /grant "*S-1-15-2-1:(RX)" | Out-Null
    if ($LASTEXITCODE -ne 0) {
        Write-Error "icacls failed on '$targetDll' with exit code $LASTEXITCODE"
        exit $LASTEXITCODE
    }

    Write-Host "Importing WIC codec & Thumbnail Provider registry keys from '$regFile'..."
    & reg.exe import $regFile
    if ($LASTEXITCODE -ne 0) {
        Write-Error "reg.exe import failed with exit code $LASTEXITCODE"
        exit $LASTEXITCODE
    }

    # Notify Windows Shell of association/codec update
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class ShellNotify {
    [DllImport("shell32.dll")]
    public static extern void SHChangeNotify(int wEventId, uint uFlags, IntPtr dwItem1, IntPtr dwItem2);
}
"@
    [ShellNotify]::SHChangeNotify(0x08000000, 0x0000, [IntPtr]::Zero, [IntPtr]::Zero)

    if ($FlushThumbCache) {
        Write-Host "Deleting cached thumbcache_*.db files and restarting explorer.exe..."
        $cacheDir = Join-Path $env:LOCALAPPDATA "Microsoft\Windows\Explorer"
        Get-ChildItem -LiteralPath $cacheDir -Filter "thumbcache_*.db" -ErrorAction SilentlyContinue |
            Remove-Item -Force -ErrorAction SilentlyContinue
    } else {
        $ie4 = Join-Path $env:SystemRoot "System32\ie4uinit.exe"
        if (Test-Path -LiteralPath $ie4) {
            & $ie4 -show | Out-Null
        }
    }
} finally {
    if ($explorerStopped -and -not (Get-Process -Name explorer -ErrorAction SilentlyContinue)) {
        Start-Process explorer.exe
    }
}

Write-Host ""
Write-Host "SUCCESS: Terasyn HEIC & MOV Media Extension installed and registered." -ForegroundColor Green
Write-Host "  DLL             : $targetDll"
Write-Host "  HEIC WIC CLSID  : {A3C7E814-92B5-4F61-8E3A-1D4C6B2F9071}"
Write-Host "  HEIC Thumb CLSID: {B4D8F925-03C6-4E72-9F4B-2E5D7C3A8182}"
Write-Host "  MOV Thumb CLSID : {C5E90A36-14D7-4F83-A05C-3F6E8D4B9293}"
Write-Host ""
Write-Host "Next verification steps (regular PowerShell):"
Write-Host "  cd C:\PROJECTS\RUST\Windows-iPhone-Thumbnails"
Write-Host "  .\target\release\cli-harness.exe thumb-provider test_assets/portrait.heic 256"
Write-Host "  .\target\release\cli-harness.exe mov-provider test_assets/sample_hdr.mov 256"
Write-Host "  .\target\release\cli-harness.exe wic-discover test_assets/portrait.heic test_assets/wic_discovered.png"
Write-Host ""
Write-Host "If File Explorer still shows previously cached thumbnails, re-run with:"
Write-Host "  .\scripts\install.ps1 -FlushThumbCache"
