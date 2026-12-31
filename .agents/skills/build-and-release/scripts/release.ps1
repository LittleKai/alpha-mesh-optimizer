<#
.SYNOPSIS
    Build & Release ALPHA Mesh Optimizer to Backblaze B2 (and GitHub Release if configured).

.PARAMETER Version
    Version string (e.g. "1.0.0" or "v1.0.0").

.PARAMETER Notes
    Release notes string.

.PARAMETER NotesFile
    Path to markdown release notes file.

.PARAMETER Targets
    Comma-separated build targets forwarded to build.ps1 (default: "windows,installer").

.PARAMETER SkipBuild
    Skip build.ps1 and use existing build/release/ artifacts.

.PARAMETER SkipChecks
    Forward -SkipChecks to build.ps1.

.PARAMETER SkipGitHub
    Skip GitHub Release step even if an origin remote exists.

.PARAMETER SkipB2
    Skip Backblaze B2 upload step.

.PARAMETER Draft
    Mark GitHub Release as draft (skips B2 overwrite).

.PARAMETER Prerelease
    Mark GitHub Release as prerelease (skips B2 overwrite).
#>

param(
    [Parameter(Mandatory = $true)]
    [string]$Version,

    [string]$Notes = "",

    [string]$NotesFile = "",

    [string]$Targets = "windows,installer",

    [switch]$SkipBuild,

    [switch]$SkipChecks,

    [switch]$SkipGitHub,

    [switch]$SkipB2,

    [switch]$Draft,

    [switch]$Prerelease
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

# --- Resolve project root ---

$ProjectRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot)))
if (-not (Test-Path (Join-Path $ProjectRoot "Cargo.toml"))) {
    $ProjectRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
}
if (-not (Test-Path (Join-Path $ProjectRoot "Cargo.toml"))) {
    $ProjectRoot = (Get-Location).Path
}
Set-Location $ProjectRoot

$SemVer = ($Version.Trim()) -replace '^v', ''
$TagVersion = "v$SemVer"

# --- Build ---

if (-not $SkipBuild) {
    $BuildScript = Join-Path $PSScriptRoot "build.ps1"
    $BuildParams = @{
        Version = $SemVer
        Targets = $Targets
    }
    if ($SkipChecks) { $BuildParams.SkipChecks = $true }
    $global:LASTEXITCODE = 0
    & $BuildScript @BuildParams
    if ($LASTEXITCODE -ne 0) {
        Write-Err "Build failed! Release aborted."
        exit 1
    }
}

$ReleaseDir = Join-Path $ProjectRoot "build\release"
$ZipFile = Join-Path $ReleaseDir "alpha-mesh-optimizer-windows-v$SemVer.zip"
if (-not (Test-Path $ZipFile)) {
    Write-Err "Expected release ZIP not found at $ZipFile"
    exit 1
}
$TargetList = $Targets.Split(',') | ForEach-Object { $_.Trim().ToLowerInvariant() } | Where-Object { $_ }
if ($TargetList -contains "installer") {
    $SetupFile = Join-Path $ReleaseDir "alpha-mesh-optimizer-setup-v$SemVer.exe"
    if (-not (Test-Path $SetupFile) -or (Get-Item $SetupFile).Length -le 0) {
        Write-Err "Expected NSIS installer not found or empty at $SetupFile"
        exit 1
    }
}

$Artifacts = Get-ChildItem $ReleaseDir -File
$UploadFiles = @($Artifacts | ForEach-Object { $_.FullName })

# --- Resolve release notes ---

function Get-ChangelogSection {
    param([string]$ChangelogPath, [string]$TargetVersion)
    if (-not (Test-Path -LiteralPath $ChangelogPath)) { return "" }
    $lines = [System.IO.File]::ReadAllText($ChangelogPath, (New-Object System.Text.UTF8Encoding($false))) -split "`r?`n"
    $start = -1
    $end = $lines.Length
    $escaped = [regex]::Escape($TargetVersion)
    for ($i = 0; $i -lt $lines.Length; $i++) {
        if ($start -eq -1) {
            if ($lines[$i] -match "^##[ \t]+\[?v?$escaped(?:\]|\s|$)") {
                $start = $i + 1
            }
        } elseif ($lines[$i] -match '^##[ \t]+') {
            $end = $i
            break
        }
    }
    if ($start -eq -1 -or $end -le $start) { return "" }
    return (($lines[$start..($end - 1)] -join "`n").Trim())
}

$ChangelogNotes = Get-ChangelogSection -ChangelogPath (Join-Path $ProjectRoot "CHANGELOG.md") -TargetVersion $SemVer
$ReleaseNotes = if ($NotesFile -and (Test-Path $NotesFile)) {
    [System.IO.File]::ReadAllText((Resolve-Path $NotesFile).Path, (New-Object System.Text.UTF8Encoding($false)))
} elseif ($Notes) {
    $Notes
} elseif ($ChangelogNotes) {
    $ChangelogNotes
} else {
    "ALPHA Mesh Optimizer $TagVersion"
}

$ReleaseUrl = ""

# --- Optional GitHub Release (only when a GitHub origin remote is configured) ---

if (-not $SkipGitHub) {
    $HasGit = Test-Path (Join-Path $ProjectRoot ".git")
    $OriginUrl = ""
    if ($HasGit) {
        $OriginUrl = (& git remote get-url origin 2>$null) -join ""
    }

    if (-not $HasGit -or -not ($OriginUrl -match 'github\.com')) {
        Write-Host "[SKIP] No GitHub origin remote configured in $ProjectRoot -- skipping GitHub Release." -ForegroundColor Yellow
    } elseif (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
        Write-Host "[SKIP] gh CLI not installed -- skipping GitHub Release." -ForegroundColor Yellow
    } else {
        Write-Step "Creating GitHub Release $TagVersion"
        & gh auth status 2>&1 | Out-Null
        if ($LASTEXITCODE -ne 0) {
            Write-Err "gh CLI not authenticated. Run 'gh auth login' or pass -SkipGitHub."
            exit 1
        }

        $TempNotesFile = [System.IO.Path]::GetTempFileName()
        try {
            [System.IO.File]::WriteAllText($TempNotesFile, $ReleaseNotes, (New-Object System.Text.UTF8Encoding($false)))
            $GhArgs = @("release", "create", $TagVersion) + $UploadFiles + @("--title", "ALPHA Mesh Optimizer $TagVersion", "--notes-file", $TempNotesFile)
            if ($Draft) { $GhArgs += "--draft" }
            if ($Prerelease) { $GhArgs += "--prerelease" }

            & gh @GhArgs
            if ($LASTEXITCODE -ne 0) {
                Write-Err "gh release create failed!"
                exit 1
            }
        } finally {
            if (Test-Path -LiteralPath $TempNotesFile) {
                Remove-Item -LiteralPath $TempNotesFile -Force -ErrorAction SilentlyContinue
            }
        }

        $ReleaseUrl = (& gh release view $TagVersion --json url -q .url 2>$null) -join ""
        Write-Success "GitHub Release published: $ReleaseUrl"
    }
}

# --- Upload to Backblaze B2 ---

if (-not $SkipB2 -and -not $Draft -and -not $Prerelease) {
    $B2Script = Join-Path $PSScriptRoot "upload-b2.ps1"
    if (Test-Path $B2Script) {
        $global:LASTEXITCODE = 0
        & $B2Script -Version $SemVer -ReleaseNotes $ReleaseNotes -HtmlUrl $ReleaseUrl
        if ($LASTEXITCODE -ne 0) {
            Write-Err "Backblaze B2 upload failed!"
            exit 1
        }
    }
} elseif ($Draft -or $Prerelease) {
    Write-Host "[SKIP] Backblaze B2 upload skipped for Draft/Prerelease." -ForegroundColor Yellow
}

Write-Step "Release $TagVersion completed!"
exit 0
