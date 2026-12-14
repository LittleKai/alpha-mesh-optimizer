<#
.SYNOPSIS
    Downloads, SHA-256 verifies, and stages LGPL FFmpeg + FFprobe for Windows x64 builds.
.DESCRIPTION
    Fetches the pinned permanent monthly BtbN LGPL shared build (`win64-lgpl-shared`),
    verifies its SHA-256 checksum, extracts only ffmpeg.exe, ffprobe.exe, shared LGPL DLLs,
    and LICENSE.txt into `<repo>/binaries/`, and enforces LGPL-only `-buildconf`.
#>

param(
    [switch]$Force
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$ProjectRoot = (Resolve-Path (Join-Path $ScriptDir "..\..\..\..")).Path
$BinDir = Join-Path $ProjectRoot "binaries"
$CacheDir = Join-Path $ProjectRoot "build\ffmpeg-cache"

# Pinned permanent monthly LGPL build from BtbN/FFmpeg-Builds (retained indefinitely).
$FfmpegArchiveName = "ffmpeg-n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1.zip"
$FfmpegUrl = "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/$FfmpegArchiveName"
$ExpectedSha256 = "ee25bbe9f737686b2184ff119cada3f3db3371e73d9a5839c63feaee84537d4e"
$MarkerFile = Join-Path $BinDir ".ffmpeg-staged-sha256"

function Verify-StagedLgpl {
    param([string]$Dir)
    $ff = Join-Path $Dir "ffmpeg.exe"
    $fp = Join-Path $Dir "ffprobe.exe"
    if (-not (Test-Path -LiteralPath $ff) -or -not (Test-Path -LiteralPath $fp)) {
        return $false
    }
    $global:LASTEXITCODE = 0
    $conf = (& $ff -hide_banner -buildconf 2>&1 | Out-String)
    if ($LASTEXITCODE -ne 0) {
        throw "Staged ffmpeg.exe failed '-buildconf' (exit $LASTEXITCODE)."
    }
    $global:LASTEXITCODE = 0
    if ($conf -match '(?i)--enable-gpl\b|--enable-nonfree\b') {
        throw "Refusing GPL/nonfree FFmpeg build (found --enable-gpl or --enable-nonfree)."
    }
    $global:LASTEXITCODE = 0
    & $fp -hide_banner -version 2>&1 | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "Staged ffprobe.exe failed '-version' (exit $LASTEXITCODE)."
    }
    $global:LASTEXITCODE = 0
    return $true
}

if (-not $Force -and (Test-Path -LiteralPath $MarkerFile)) {
    $firstLine = Get-Content -LiteralPath $MarkerFile -Encoding UTF8 -ErrorAction SilentlyContinue | Select-Object -First 1
    $recorded = if ($null -ne $firstLine) { $firstLine.Trim() } else { "" }
    if ($recorded -eq $ExpectedSha256 -and (Verify-StagedLgpl $BinDir)) {
        Write-Host "[OK] Bundled Windows LGPL FFmpeg already staged and verified ($ExpectedSha256)" -ForegroundColor Green
        exit 0
    }
}

New-Item -ItemType Directory -Path $CacheDir -Force | Out-Null
$ZipPath = Join-Path $CacheDir $FfmpegArchiveName

$NeedDownload = $true
if (Test-Path -LiteralPath $ZipPath) {
    $curHash = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($curHash -eq $ExpectedSha256) {
        Write-Host "[INFO] Using cached FFmpeg archive: $ZipPath" -ForegroundColor Cyan
        $NeedDownload = $false
    } else {
        Write-Host "[WARN] Cached archive SHA-256 mismatch; re-downloading..." -ForegroundColor Yellow
        Remove-Item -LiteralPath $ZipPath -Force
    }
}

if ($NeedDownload) {
    Write-Host "[INFO] Downloading pinned LGPL FFmpeg ($FfmpegArchiveName)..." -ForegroundColor Cyan
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 300 -Uri $FfmpegUrl -OutFile $ZipPath
    $actualHash = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualHash -ne $ExpectedSha256) {
        Remove-Item -LiteralPath $ZipPath -Force -ErrorAction SilentlyContinue
        throw "SHA-256 mismatch for $FfmpegArchiveName! Expected=$ExpectedSha256, Actual=$actualHash"
    }
    Write-Host "[OK] Verified SHA-256: $actualHash" -ForegroundColor Green
}

$ExtractTmp = Join-Path $CacheDir "extract-tmp"
if (Test-Path -LiteralPath $ExtractTmp) {
    Remove-Item -LiteralPath $ExtractTmp -Recurse -Force
}
Expand-Archive -LiteralPath $ZipPath -DestinationPath $ExtractTmp -Force

$TopDir = Get-ChildItem -LiteralPath $ExtractTmp -Directory | Select-Object -First 1
if (-not $TopDir) {
    throw "Unexpected archive layout in $FfmpegArchiveName (missing top-level folder)."
}
$SrcBinDir = Join-Path $TopDir.FullName "bin"
if (-not (Test-Path -LiteralPath (Join-Path $SrcBinDir "ffmpeg.exe")) -or -not (Test-Path -LiteralPath (Join-Path $SrcBinDir "ffprobe.exe"))) {
    throw "Archive $FfmpegArchiveName is missing bin/ffmpeg.exe or bin/ffprobe.exe."
}

if (Test-Path -LiteralPath $BinDir) {
    Remove-Item -LiteralPath $BinDir -Recurse -Force
}
New-Item -ItemType Directory -Path $BinDir -Force | Out-Null

Copy-Item -LiteralPath (Join-Path $SrcBinDir "ffmpeg.exe") -Destination (Join-Path $BinDir "ffmpeg.exe") -Force
Copy-Item -LiteralPath (Join-Path $SrcBinDir "ffprobe.exe") -Destination (Join-Path $BinDir "ffprobe.exe") -Force

Get-ChildItem -LiteralPath $SrcBinDir -File -Filter "*.dll" | ForEach-Object {
    Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $BinDir $_.Name) -Force
}

$LicenseSrc = Join-Path $TopDir.FullName "LICENSE.txt"
if (Test-Path -LiteralPath $LicenseSrc) {
    Copy-Item -LiteralPath $LicenseSrc -Destination (Join-Path $BinDir "LICENSE.txt") -Force
}

Remove-Item -LiteralPath $ExtractTmp -Recurse -Force -ErrorAction SilentlyContinue

if (-not (Verify-StagedLgpl $BinDir)) {
    throw "Staged LGPL FFmpeg verification failed."
}

$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($MarkerFile, "$ExpectedSha256`n", $Utf8NoBom)

$DllCount = (Get-ChildItem -LiteralPath $BinDir -File -Filter "*.dll").Count
$TotalMb = [math]::Round(((Get-ChildItem -LiteralPath $BinDir -File | Measure-Object -Property Length -Sum).Sum / 1MB), 2)
Write-Host "[OK] Staged Windows LGPL FFmpeg + FFprobe + $DllCount DLL(s) ($TotalMb MB) -> $BinDir" -ForegroundColor Green
exit 0
