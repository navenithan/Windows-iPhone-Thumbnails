#Requires -Version 5.1
<#
.SYNOPSIS
    Unregisters and removes Terasyn HEIC WIC Decoder (iphone_media_ext.dll).
.DESCRIPTION
    Removes the COM CLSID and WIC Bitmap Decoders Category entries, deletes
    C:\Program Files\TerasynMediaCodecs\iphone_media_ext.dll, and notifies Windows Shell.
    (Leaves terasyn_hevc_mft.dll untouched; uninstall that separately via Terasyn-HEVC-MFT.)
#>
[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Verify Administrator privileges
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Please run uninstall.ps1 from an elevated (Administrator) PowerShell terminal."
    exit 1
}

$clsidWicKey   = "HKLM\SOFTWARE\Classes\CLSID\{A3C7E814-92B5-4F61-8E3A-1D4C6B2F9071}"
$clsidThumbKey = "HKLM\SOFTWARE\Classes\CLSID\{B4D8F925-03C6-4E72-9F4B-2E5D7C3A8182}"
$clsidMovKey   = "HKLM\SOFTWARE\Classes\CLSID\{C5E90A36-14D7-4F83-A05C-3F6E8D4B9293}"
$wicCatKey     = "HKLM\SOFTWARE\Classes\CLSID\{7ED96837-96F0-4812-B211-F13C24117ED3}\Instance\{A3C7E814-92B5-4F61-8E3A-1D4C6B2F9071}"
$defaultPhotoThumb = "{C7657C4A-9F68-40fa-A4DF-96BC08EB3551}"
$defaultVideoThumb = "{9DBD2C50-62AD-11D0-B806-00C04FD706EC}"
$targetDll     = "C:\Program Files\TerasynMediaCodecs\iphone_media_ext.dll"

Write-Host "Restoring default Windows Photo & Video Thumbnail Providers for .heic / .heif / .mov..."
& reg.exe add "HKLM\SOFTWARE\Classes\.heic\ShellEx\{e357fccd-a995-4576-b01f-234630154e96}" /ve /t REG_SZ /d $defaultPhotoThumb /f | Out-Null
& reg.exe add "HKLM\SOFTWARE\Classes\.heif\ShellEx\{e357fccd-a995-4576-b01f-234630154e96}" /ve /t REG_SZ /d $defaultPhotoThumb /f | Out-Null
& reg.exe add "HKLM\SOFTWARE\Classes\SystemFileAssociations\.heic\ShellEx\{e357fccd-a995-4576-b01f-234630154e96}" /ve /t REG_SZ /d $defaultPhotoThumb /f | Out-Null
& reg.exe add "HKLM\SOFTWARE\Classes\SystemFileAssociations\.heif\ShellEx\{e357fccd-a995-4576-b01f-234630154e96}" /ve /t REG_SZ /d $defaultPhotoThumb /f | Out-Null
& reg.exe add "HKLM\SOFTWARE\Classes\.mov\ShellEx\{e357fccd-a995-4576-b01f-234630154e96}" /ve /t REG_SZ /d $defaultVideoThumb /f | Out-Null
& reg.exe delete "HKLM\SOFTWARE\Classes\SystemFileAssociations\.mov\ShellEx\{e357fccd-a995-4576-b01f-234630154e96}" /f 2>$null | Out-Null

Write-Host "Removing WIC Category registration..."
& reg.exe delete $wicCatKey /f 2>$null | Out-Null

Write-Host "Removing COM CLSID registrations..."
& reg.exe delete $clsidWicKey /f 2>$null | Out-Null
& reg.exe delete $clsidThumbKey /f 2>$null | Out-Null
& reg.exe delete $clsidMovKey /f 2>$null | Out-Null

if (Test-Path -LiteralPath $targetDll) {
    Write-Host "Removing '$targetDll'..."
    Remove-Item -LiteralPath $targetDll -Force
} else {
    Write-Host "DLL not found at '$targetDll'; already removed."
}

Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class ShellNotifyUninstall {
    [DllImport("shell32.dll")]
    public static extern void SHChangeNotify(int wEventId, uint uFlags, IntPtr dwItem1, IntPtr dwItem2);
}
"@
[ShellNotifyUninstall]::SHChangeNotify(0x08000000, 0x0000, [IntPtr]::Zero, [IntPtr]::Zero)

Write-Host "SUCCESS: Terasyn HEIC WIC Decoder uninstalled." -ForegroundColor Green
