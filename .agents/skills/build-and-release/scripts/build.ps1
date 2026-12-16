<#
.SYNOPSIS
    Build ALPHA Mesh Optimizer Windows Desktop & CLI release.

.DESCRIPTION
    - Update version in Cargo.toml, package.json, and src-tauri/tauri.conf.json
    - Run pre-build verification (cargo test, cargo clippy, npm run build)
    - Build release binaries (alpha-mesh-optimizer.exe + mesh-opt-cli.exe)
    - Package portable Windows ZIP (and optional NSIS/MSI setup) into build/release/

.PARAMETER Version
    Semantic version string (e.g. "1.0.0" or "v1.0.0").

.PARAMETER Targets
    Comma-separated build targets: "windows,installer" (default: Portable ZIP + NSIS setup), "windows" (ZIP only), "cli".

.PARAMETER SkipVersionUpdate
    Skip updating version fields in project manifests.

.PARAMETER SkipChecks
    Skip cargo test, cargo clippy, and tsc checks before building.
#>

param(
    [Parameter(Mandatory = $true)]
    [string]$Version,

    [string]$Targets = "windows,installer",

    [switch]$SkipVersionUpdate,

    [switch]$SkipChecks,

    [switch]$SkipFfmpeg
)

$ErrorActionPreference = "Stop"

function Write-Step {
    param([string]$Message)
    Write-Host ""
    Write-Host "=== $Message ===" -ForegroundColor Cyan
    Write-Host ""
}

function Write-Success {
    param([string]$Message)
    Write-Host "[OK] $Message" -ForegroundColor Green
}

function Write-Err {
    param([string]$Message)
    Write-Host "[ERROR] $Message" -ForegroundColor Red
}

function Write-Utf8NoBom {
    param([string]$FilePath, [string]$Text)
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($FilePath, $Text, $utf8NoBom)
}

# --- Resolve project root ---

$ProjectRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot)))
if (-not (Test-Path (Join-Path $ProjectRoot "Cargo.toml"))) {
    $ProjectRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
}
if (-not (Test-Path (Join-Path $ProjectRoot "Cargo.toml"))) {
    $ProjectRoot = (Get-Location).Path
}
if (-not (Test-Path (Join-Path $ProjectRoot "Cargo.toml")) -or -not (Test-Path (Join-Path $ProjectRoot "src-tauri\tauri.conf.json"))) {
    Write-Err "Could not locate Cargo.toml and src-tauri\tauri.conf.json from $ProjectRoot."
    exit 1
}

Set-Location $ProjectRoot

# --- Parse & validate version ---

$SemVer = ($Version.Trim()) -replace '^v', ''
if ($SemVer -notmatch '^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$') {
    Write-Err "Invalid semantic version: '$Version' (expected e.g. 1.0.0 or v1.0.0)."
    exit 1
}
$TagVersion = "v$SemVer"

$TargetList = $Targets.Split(',') | ForEach-Object { $_.Trim().ToLower() } | Where-Object { $_ }
$BuildWindows = ($TargetList -contains "windows") -or ($TargetList -contains "installer")
$BuildInstaller = $TargetList -contains "installer"
$BuildCliOnly = ($TargetList -contains "cli") -and (-not $BuildWindows)

Write-Host "Project root : $ProjectRoot"
Write-Host "Version      : $SemVer ($TagVersion)"
Write-Host "Targets      : $($TargetList -join ', ')"

# --- Update version manifests (UTF-8 without BOM) ---

if (-not $SkipVersionUpdate) {
    Write-Step "Updating version to $SemVer"

    $CargoPath = Join-Path $ProjectRoot "Cargo.toml"
    $CargoText = [System.IO.File]::ReadAllText($CargoPath, (New-Object System.Text.UTF8Encoding($false)))
    $UpdatedCargo = [regex]::Replace(
        $CargoText,
        '(\[workspace\.package\][\s\S]*?^version\s*=\s*")[^"]+(")',
        ('${1}' + $SemVer + '${2}'),
        [System.Text.RegularExpressions.RegexOptions]::Multiline
    )
    Write-Utf8NoBom -FilePath $CargoPath -Text $UpdatedCargo
    Write-Success "Cargo.toml -> $SemVer"

    $PkgPath = Join-Path $ProjectRoot "package.json"
    $PkgText = [System.IO.File]::ReadAllText($PkgPath, (New-Object System.Text.UTF8Encoding($false)))
    $UpdatedPkg = [regex]::Replace($PkgText, '("version"\s*:\s*")[^"]+(")', ('${1}' + $SemVer + '${2}'), 1)
    Write-Utf8NoBom -FilePath $PkgPath -Text $UpdatedPkg
    Write-Success "package.json -> $SemVer"

    $TauriPath = Join-Path $ProjectRoot "src-tauri\tauri.conf.json"
    $TauriText = [System.IO.File]::ReadAllText($TauriPath, (New-Object System.Text.UTF8Encoding($false)))
    $UpdatedTauri = [regex]::Replace($TauriText, '("version"\s*:\s*")[^"]+(")', ('${1}' + $SemVer + '${2}'), 1)
    Write-Utf8NoBom -FilePath $TauriPath -Text $UpdatedTauri
    Write-Success "src-tauri/tauri.conf.json -> $SemVer"
}

# --- Pre-build checks ---

if (-not $SkipChecks) {
    Write-Step "Running pre-build checks (cargo test, clippy, frontend build)"

    & cmd /c "cargo test --workspace"
    if ($LASTEXITCODE -ne 0) {
        Write-Err "cargo test --workspace failed!"
        exit 1
    }
    Write-Success "cargo test passed"

    & cmd /c "cargo clippy --workspace --all-targets -- -D warnings"
    if ($LASTEXITCODE -ne 0) {
        Write-Err "cargo clippy failed!"
        exit 1
    }
    Write-Success "cargo clippy clean"

    & cmd /c "npm run build"
    if ($LASTEXITCODE -ne 0) {
        Write-Err "Frontend build (tsc && vite build) failed!"
        exit 1
    }
    Write-Success "Frontend dist/ built"
}

# --- Build CLI ---

Write-Step "Building release CLI (mesh-opt-cli.exe)"
& cmd /c "cargo build --release -p mesh-opt-cli"
if ($LASTEXITCODE -ne 0) {
    Write-Err "cargo build --release -p mesh-opt-cli failed!"
    exit 1
}

$CliExe = Join-Path $ProjectRoot "target\release\mesh-opt-cli.exe"
if (-not (Test-Path $CliExe)) {
    Write-Err "Missing built CLI at $CliExe"
    exit 1
}
Write-Success "CLI built: $CliExe"

if ($BuildCliOnly) {
    Write-Step "CLI-only build completed!"
    exit 0
}

# --- Build Tauri Desktop App ---

$ReleaseDir = Join-Path $ProjectRoot "build\release"
if (Test-Path $ReleaseDir) {
    Remove-Item $ReleaseDir -Recurse -Force
}
New-Item -ItemType Directory -Path $ReleaseDir -Force | Out-Null

if ($BuildWindows) {
    # --- Stage & verify bundled LGPL FFmpeg BEFORE Tauri NSIS bundle so both NSIS and Portable ZIP include it ---
    $NoticesPath = Join-Path $ProjectRoot "THIRD_PARTY_NOTICES.md"
    $BundledBinDir = Join-Path $ProjectRoot "binaries"
    $BundledFfmpeg = Join-Path $BundledBinDir "ffmpeg.exe"
    $BundledFfprobe = Join-Path $BundledBinDir "ffprobe.exe"
    if (-not $SkipFfmpeg) {
        Write-Step "Staging bundled Windows LGPL FFmpeg + FFprobe"
        $StageFfmpegScript = Join-Path $PSScriptRoot "stage-ffmpeg-windows.ps1"
        $global:LASTEXITCODE = 0
        & $StageFfmpegScript
        if ($LASTEXITCODE -ne 0) {
            Write-Err "stage-ffmpeg-windows.ps1 failed (exit $LASTEXITCODE)."
            exit 1
        }
        $global:LASTEXITCODE = 0
    }
    $HasFfmpeg = Test-Path -LiteralPath $BundledFfmpeg
    $HasFfprobe = Test-Path -LiteralPath $BundledFfprobe
    if (-not $SkipFfmpeg -and (-not $HasFfmpeg -or -not $HasFfprobe)) {
        Write-Err "Bundled FFmpeg sidecar missing in binaries/ (pass -SkipFfmpeg to build without FFmpeg)."
        exit 1
    }
    if (-not $SkipFfmpeg -and $HasFfmpeg -and $HasFfprobe) {
        if (-not (Test-Path -LiteralPath $NoticesPath)) {
            Write-Err "THIRD_PARTY_NOTICES.md is required when bundling LGPL FFmpeg sidecar."
            exit 1
        }
        $global:LASTEXITCODE = 0
        $BuildConf = (& $BundledFfmpeg -hide_banner -buildconf 2>&1 | Out-String)
        if ($LASTEXITCODE -ne 0) {
            Write-Err "Bundled binaries/ffmpeg.exe failed '-buildconf' verification (exit $LASTEXITCODE)."
            exit 1
        }
        $global:LASTEXITCODE = 0
        if ($BuildConf -match '(?i)--enable-gpl\b|--enable-nonfree\b') {
            Write-Err "Refusing to bundle GPL/nonfree FFmpeg build (found --enable-gpl or --enable-nonfree in -buildconf). Stage an LGPL build instead."
            exit 1
        }
        $FfmpegSha = (Get-FileHash -LiteralPath $BundledFfmpeg -Algorithm SHA256).Hash.ToLowerInvariant()
        $FfprobeSha = (Get-FileHash -LiteralPath $BundledFfprobe -Algorithm SHA256).Hash.ToLowerInvariant()
        Write-Success "Verified LGPL FFmpeg sidecar (ffmpeg=$FfmpegSha, ffprobe=$FfprobeSha)"
    } else {
        Write-Host "[INFO] No binaries/ffmpeg.exe + ffprobe.exe staged; app will use system FFmpeg or user --ffmpeg-dir." -ForegroundColor Yellow
    }

    if ($BuildInstaller) {
        $NsisOutDir = Join-Path $ProjectRoot "target\release\bundle\nsis"
        if (Test-Path -LiteralPath $NsisOutDir) {
            Remove-Item -LiteralPath $NsisOutDir -Recurse -Force
        }
        $NsisConfig = Join-Path $ProjectRoot "src-tauri\tauri.windows-nsis.conf.json"
        if (-not (Test-Path -LiteralPath $NsisConfig)) {
            Write-Err "Missing NSIS bundle config: $NsisConfig"
            exit 1
        }
        $IncludeBundledFfmpeg = (-not $SkipFfmpeg -and $HasFfmpeg -and $HasFfprobe)
        $TempNsisConfig = $null
        $ConfigArg = "src-tauri/tauri.windows-nsis.conf.json"
        if (-not $IncludeBundledFfmpeg) {
            $TempNsisConfig = Join-Path $ProjectRoot "src-tauri\.tauri.windows-nsis.no-ffmpeg.conf.json"
            $NoFfmpegJson = @"
{
  "bundle": {
    "targets": ["nsis"],
    "resources": {
      "../target/release/mesh-opt-cli.exe": "mesh-opt-cli.exe",
      "../THIRD_PARTY_NOTICES.md": "THIRD_PARTY_NOTICES.md"
    },
    "windows": {
      "nsis": {
        "installMode": "currentUser",
        "installerHooks": "./nsis/hooks.nsh"
      }
    }
  }
}
"@
            Write-Utf8NoBom -FilePath $TempNsisConfig -Text $NoFfmpegJson
            $ConfigArg = "src-tauri/.tauri.windows-nsis.no-ffmpeg.conf.json"
        }
        Write-Step "Building Windows Desktop + NSIS Installer (release)"
        try {
            & cmd /c "npx tauri build --bundles nsis --config $ConfigArg"
            $TauriBuildExit = $LASTEXITCODE
        } finally {
            if ($TempNsisConfig -and (Test-Path -LiteralPath $TempNsisConfig)) {
                Remove-Item -LiteralPath $TempNsisConfig -Force -ErrorAction SilentlyContinue
            }
        }
        $global:LASTEXITCODE = $TauriBuildExit
    } else {
        Write-Step "Building Windows Desktop (release --no-bundle)"
        & cmd /c "npx tauri build --no-bundle"
    }
    if ($LASTEXITCODE -ne 0) {
        Write-Err "npx tauri build failed!"
        exit 1
    }

    $GuiExe = Join-Path $ProjectRoot "target\release\alpha-mesh-optimizer.exe"
    if (-not (Test-Path $GuiExe)) {
        Write-Err "Desktop binary not found at $GuiExe"
        exit 1
    }

    # --- Package portable ZIP (GUI + CLI + notices + quickstart) ---

    $StageDir = Join-Path $ReleaseDir "portable-staging"
    New-Item -ItemType Directory -Path $StageDir -Force | Out-Null

    Copy-Item $GuiExe (Join-Path $StageDir "alpha-mesh-optimizer.exe") -Force
    Copy-Item $CliExe (Join-Path $StageDir "mesh-opt-cli.exe") -Force

    if (Test-Path $NoticesPath) {
        Copy-Item $NoticesPath (Join-Path $StageDir "THIRD_PARTY_NOTICES.md") -Force
    }

    if (-not $SkipFfmpeg -and $HasFfmpeg -and $HasFfprobe) {
        $StageBinDir = Join-Path $StageDir "binaries"
        New-Item -ItemType Directory -Path $StageBinDir -Force | Out-Null
        Copy-Item -LiteralPath $BundledFfmpeg -Destination (Join-Path $StageBinDir "ffmpeg.exe") -Force
        Copy-Item -LiteralPath $BundledFfprobe -Destination (Join-Path $StageBinDir "ffprobe.exe") -Force
        Get-ChildItem -LiteralPath $BundledBinDir -File | Where-Object {
            $_.Name -like "*.dll" -or $_.Name -like "LICENSE*" -or $_.Name -like "COPYING*"
        } | ForEach-Object {
            Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $StageBinDir $_.Name) -Force
        }
    }

    $QuickStart = @"
ALPHA Mesh Optimizer v$SemVer $([char]0x2014) Portable Windows Package
======================================================

1. GUI Desktop App & Local Web Bridge:
   Run 'alpha-mesh-optimizer.exe' (requires Windows 10/11 64-bit + Microsoft Edge WebView2 Runtime).
   Turn on 'Web Bridge' in the top bar (127.0.0.1:47821) to connect with ALPHA Creative LED Studio Web.
   (For 1-click install with automatic protocol registration, PATH CLI, and Windows autostart tray,
   use 'alpha-mesh-optimizer-setup-v$SemVer.exe'.)

2. Batch CLI & Headless Local Bridge:
   .\mesh-opt-cli.exe serve --port 47821
   .\mesh-opt-cli.exe optimize <input.fbx|.glb|.gltf|.obj> -o <output.glb> --ratio 0.5 --max-tex 2048
   .\mesh-opt-cli.exe optimize <project.ledstudio> -o <project-optimized.ledstudio> --ratio 0.5 [--optimize-characters] [--optimize-videos]
   .\mesh-opt-cli.exe video-analyze <clip.mp4>
   .\mesh-opt-cli.exe video-optimize <clip.mp4> -o <clip-optimized.mp4> --max-height 1080 --max-fps 30 --crf 24 [--strip-audio]
   (For encrypted .ledstudio files, set LEDSTUDIO_PASSWORD in environment or pass --password)

3. Download & Documentation:
   https://giaiphapsangtao.com/studio/mesh-optimizer
"@
    Write-Utf8NoBom -FilePath (Join-Path $StageDir "README-QUICKSTART.txt") -Text $QuickStart

    $ZipDest = Join-Path $ReleaseDir "alpha-mesh-optimizer-windows-v$SemVer.zip"
    Write-Step "Compressing Windows Portable -> ZIP"
    Compress-Archive -Path "$StageDir\*" -DestinationPath $ZipDest -Force
    Remove-Item $StageDir -Recurse -Force

    $ZipSize = [math]::Round((Get-Item $ZipDest).Length / 1MB, 2)
    Write-Success "Windows Portable ZIP: $ZipDest ($ZipSize MB)"

    if ($BuildInstaller) {
        $NsisOutDir = Join-Path $ProjectRoot "target\release\bundle\nsis"
        $NsisPattern = "*_${SemVer}_x64-setup.exe"
        $NsisMatches = @(Get-ChildItem -Path $NsisOutDir -Filter $NsisPattern -File -ErrorAction SilentlyContinue)
        if ($NsisMatches.Count -ne 1) {
            Write-Err "Expected exactly 1 NSIS installer matching '$NsisPattern' in $NsisOutDir, found $($NsisMatches.Count)."
            exit 1
        }
        $SetupDest = Join-Path $ReleaseDir "alpha-mesh-optimizer-setup-v$SemVer.exe"
        Copy-Item -LiteralPath $NsisMatches[0].FullName -Destination $SetupDest -Force
        $SetupSize = [math]::Round((Get-Item $SetupDest).Length / 1MB, 2)
        Write-Success "NSIS Installer: $SetupDest ($SetupSize MB)"
    }
}

# --- Summary ---

Write-Step "Build completed!"
$Artifacts = Get-ChildItem $ReleaseDir -File
Write-Host "Artifacts in build/release/:" -ForegroundColor Yellow
foreach ($f in $Artifacts) {
    $Size = [math]::Round($f.Length / 1MB, 2)
    Write-Host "  - $($f.Name)  ($Size MB)"
}

Write-Host ""
Write-Host "Next step: run release.ps1 to publish to Backblaze B2 (and optional GitHub Release)." -ForegroundColor Cyan
exit 0
