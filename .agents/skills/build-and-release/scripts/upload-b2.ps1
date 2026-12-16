<#
.SYNOPSIS
    Upload ALPHA Mesh Optimizer release binaries and version.json to Backblaze B2.

.DESCRIPTION
    Uses Backblaze B2 Native API (v3) to upload files directly from build/release/
    to bucket `alpha-studio` under `mesh-optimizer-app/`:
      - mesh-optimizer-app/releases/alpha-mesh-optimizer-windows-v<version>.zip
      - (optional) mesh-optimizer-app/releases/alpha-mesh-optimizer-setup-v<version>.exe|.msi
      - mesh-optimizer-app/version.json
    Also prunes older versions in `mesh-optimizer-app/releases/`, keeping the `$KeepVersions` newest.

.PARAMETER Version
    Version string (e.g. "1.0.0" or "v1.0.0").

.PARAMETER ReleaseNotes
    Release notes markdown/text stored in version.json `body`.

.PARAMETER HtmlUrl
    Optional GitHub Release URL for `html_url` in version.json.

.PARAMETER KeepVersions
    Number of latest release versions to retain in B2 (default: 3).
#>

param(
    [Parameter(Mandatory = $true)]
    [string]$Version,

    [string]$ReleaseNotes = "",

    [string]$ReleaseNotesFile = "",

    [string]$HtmlUrl = "",

    [int]$KeepVersions = 3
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
$AppPrefix = "mesh-optimizer-app"

# --- Load B2 credentials from env or alpha-studio-backend/.env ---

$BackendEnv = [System.IO.Path]::GetFullPath((Join-Path $ProjectRoot "..\..\alpha-studio-backend\.env"))
if (Test-Path $BackendEnv) {
    foreach ($line in Get-Content $BackendEnv -Encoding UTF8) {
        if ($line -match '^\s*([^#=]+?)\s*=\s*(.*)\s*$') {
            $k = $Matches[1].Trim()
            $v = $Matches[2].Trim()
            if (-not [Environment]::GetEnvironmentVariable($k)) {
                [Environment]::SetEnvironmentVariable($k, $v, "Process")
            }
        }
    }
}

$B2KeyId = [Environment]::GetEnvironmentVariable("B2_ACCESS_KEY_ID")
$B2AppKey = [Environment]::GetEnvironmentVariable("B2_SECRET_ACCESS_KEY")
$BucketName = [Environment]::GetEnvironmentVariable("B2_BUCKET_NAME")
$CdnBase = [Environment]::GetEnvironmentVariable("CDN_BASE_URL")

if (-not $B2KeyId -or -not $B2AppKey) {
    Write-Err "B2_ACCESS_KEY_ID or B2_SECRET_ACCESS_KEY not found in environment or $BackendEnv"
    exit 1
}
if (-not $BucketName) { $BucketName = "alpha-studio" }
if (-not $CdnBase) { $CdnBase = "https://download.giaiphapsangtao.com/file/$BucketName" }
$CdnBase = $CdnBase.TrimEnd('/')

$ExpectedCdnBase = "https://download.giaiphapsangtao.com/file/alpha-studio"
if ($CdnBase -cne $ExpectedCdnBase) {
    Write-Err "CDN URL '$CdnBase' does not match updater.rs RELEASE_PREFIX ('$ExpectedCdnBase/$AppPrefix/releases/'). Refusing to publish broken update manifest."
    exit 1
}

# --- Locate build artifacts ---

$ReleaseDir = Join-Path $ProjectRoot "build\release"
if (-not (Test-Path $ReleaseDir)) {
    Write-Err "Release dir not found: $ReleaseDir. Run build.ps1 first."
    exit 1
}

$AllowedExt = @(".zip", ".dmg", ".gz", ".exe", ".msi")
$Files = @(Get-ChildItem $ReleaseDir -File | Where-Object {
    -not $_.Name.StartsWith(".") -and ($AllowedExt -contains $_.Extension.ToLowerInvariant())
})
if ($Files.Count -eq 0) {
    Write-Err "No release artifacts found in $ReleaseDir"
    exit 1
}

# --- B2 Authorize ---

Write-Step "Authorizing Backblaze B2"

$AuthBytes = [System.Text.Encoding]::UTF8.GetBytes("${B2KeyId}:${B2AppKey}")
$AuthHeader = "Basic " + [Convert]::ToBase64String($AuthBytes)

$AuthResp = Invoke-RestMethod `
    -Uri "https://api.backblazeb2.com/b2api/v3/b2_authorize_account" `
    -Method Get `
    -Headers @{ Authorization = $AuthHeader }

$ApiUrl = $AuthResp.apiInfo.storageApi.apiUrl
$AuthToken = $AuthResp.authorizationToken
$AccountId = $AuthResp.accountId

$BucketId = $AuthResp.apiInfo.storageApi.bucketId
if (-not $BucketId) {
    $BucketsResp = Invoke-RestMethod `
        -Uri "$ApiUrl/b2api/v3/b2_list_buckets" `
        -Method Post `
        -Headers @{ Authorization = $AuthToken; "Content-Type" = "application/json" } `
        -Body (@{ accountId = $AccountId; bucketName = $BucketName } | ConvertTo-Json)
    $Bucket = $BucketsResp.buckets | Where-Object { $_.bucketName -eq $BucketName } | Select-Object -First 1
    if (-not $Bucket) {
        Write-Err "Bucket '$BucketName' not found!"
        exit 1
    }
    $BucketId = $Bucket.bucketId
}

Write-Success "Authorized B2 bucket '$BucketName' ($BucketId)"

function Upload-B2File {
    param([string]$LocalPath, [string]$RemoteKey, [string]$ContentType = "b2/x-auto")

    $UploadUrlResp = Invoke-RestMethod `
        -Uri "$ApiUrl/b2api/v3/b2_get_upload_url?bucketId=$BucketId" `
        -Method Get `
        -Headers @{ Authorization = $AuthToken }

    $FileBytes = [System.IO.File]::ReadAllBytes($LocalPath)
    $Sha1 = [System.BitConverter]::ToString(
        ([System.Security.Cryptography.SHA1]::Create()).ComputeHash($FileBytes)
    ).Replace("-", "").ToLower()

    $EncodedKey = [System.Uri]::EscapeDataString($RemoteKey).Replace("%2F", "/")

    $Headers = @{
        Authorization       = $UploadUrlResp.authorizationToken
        "X-Bz-File-Name"    = $EncodedKey
        "Content-Type"      = $ContentType
        "X-Bz-Content-Sha1" = $Sha1
    }

    $Resp = Invoke-RestMethod `
        -Uri $UploadUrlResp.uploadUrl `
        -Method Post `
        -Headers $Headers `
        -Body $FileBytes

    $SizeMb = [math]::Round($FileBytes.Length / 1MB, 2)
    Write-Success "Uploaded $RemoteKey ($SizeMb MB)"
    return $Resp
}

# --- Upload Artifacts & Build version.json ---

Write-Step "Uploading release artifacts to B2 ($AppPrefix/)"

$AssetsList = @()

foreach ($f in $Files) {
    if ($f.Length -le 0) {
        Write-Err "Refusing to upload empty artifact: $($f.FullName)"
        exit 1
    }
    $RemoteKey = "$AppPrefix/releases/$($f.Name)"
    $MimeType = switch ($f.Extension.ToLowerInvariant()) {
        ".zip" { "application/zip" }
        ".dmg" { "application/x-apple-diskimage" }
        ".gz"  { "application/gzip" }
        ".exe" { "application/vnd.microsoft.portable-executable" }
        ".msi" { "application/x-msi" }
        default { "application/octet-stream" }
    }

    Upload-B2File -LocalPath $f.FullName -RemoteKey $RemoteKey -ContentType $MimeType | Out-Null

    $PublicUrl = "$CdnBase/$RemoteKey"
    $Sha256 = (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Sha256.Length -ne 64) {
        Write-Err "Failed to compute valid SHA-256 for $($f.FullName)"
        exit 1
    }
    $AssetsList += [ordered]@{
        name                 = $f.Name
        browser_download_url = $PublicUrl
        size                 = $f.Length
        content_type         = $MimeType
        sha256               = $Sha256
    }
}

if (-not $ReleaseNotes -and $ReleaseNotesFile -and (Test-Path -LiteralPath $ReleaseNotesFile)) {
    $ReleaseNotes = [System.IO.File]::ReadAllText($ReleaseNotesFile, (New-Object System.Text.UTF8Encoding($false)))
}

$PublishedAt = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
$ManifestObj = [ordered]@{
    tag_name     = $TagVersion
    version      = $SemVer
    name         = "ALPHA Mesh Optimizer $TagVersion"
    body         = $(if ($ReleaseNotes) { $ReleaseNotes } else { "Release $TagVersion" })
    published_at = $PublishedAt
    html_url     = $HtmlUrl
    assets       = @($AssetsList)
}

$ManifestJson = $ManifestObj | ConvertTo-Json -Depth 5
$TempManifest = Join-Path $ReleaseDir "version.json"
[System.IO.File]::WriteAllText($TempManifest, $ManifestJson, (New-Object System.Text.UTF8Encoding($false)))

Upload-B2File -LocalPath $TempManifest -RemoteKey "$AppPrefix/version.json" -ContentType "application/json; charset=utf-8" | Out-Null
Remove-Item $TempManifest -Force -ErrorAction SilentlyContinue

# --- Retention Cleanup: keep newest $KeepVersions ---

Write-Step "B2 Retention Cleanup (keeping $KeepVersions newest versions)"

try {
    $ListResp = Invoke-RestMethod `
        -Uri "$ApiUrl/b2api/v3/b2_list_file_names" `
        -Method Post `
        -Headers @{ Authorization = $AuthToken; "Content-Type" = "application/json" } `
        -Body (@{ bucketId = $BucketId; prefix = "$AppPrefix/releases/"; maxFileCount = 200 } | ConvertTo-Json)

    $AllFiles = $ListResp.files
    if ($AllFiles -and $AllFiles.Count -gt 0) {
        $VersionGroups = @{}
        foreach ($bf in $AllFiles) {
            if ($bf.fileName -match '-v(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+?)?)\.(?:tar\.gz|zip|dmg|exe|msi)$') {
                $ver = $Matches[1]
                if (-not $VersionGroups.ContainsKey($ver)) { $VersionGroups[$ver] = @() }
                $VersionGroups[$ver] += $bf
            }
        }

        $SortedVersions = $VersionGroups.Keys | Sort-Object {
            try { [version]($_ -replace '[-+].*$', '') } catch { [version]"0.0.0" }
        } -Descending

        Write-Host "Found $($SortedVersions.Count) version(s) in B2: $($SortedVersions -join ', ')"
        if ($SortedVersions.Count -gt $KeepVersions) {
            $VersionsToDelete = $SortedVersions | Select-Object -Skip $KeepVersions
            foreach ($oldVer in $VersionsToDelete) {
                Write-Host "Pruning old version v$oldVer..." -ForegroundColor Yellow
                foreach ($oldFile in $VersionGroups[$oldVer]) {
                    try {
                        Invoke-RestMethod `
                            -Uri "$ApiUrl/b2api/v3/b2_delete_file_version" `
                            -Method Post `
                            -Headers @{ Authorization = $AuthToken; "Content-Type" = "application/json" } `
                            -Body (@{ fileName = $oldFile.fileName; fileId = $oldFile.fileId } | ConvertTo-Json) | Out-Null
                        Write-Host "  Deleted: $($oldFile.fileName)"
                    } catch {
                        Write-Host "  [WARN] Could not delete $($oldFile.fileName): $_" -ForegroundColor Yellow
                    }
                }
            }
        } else {
            Write-Host "All $($SortedVersions.Count) version(s) within limit ($KeepVersions). Nothing pruned."
        }
    }
} catch {
    Write-Host "[WARN] Retention cleanup skipped: $_" -ForegroundColor Yellow
}

Write-Step "Backblaze B2 Upload Complete!"
Write-Host "Manifest URL : $CdnBase/$AppPrefix/version.json" -ForegroundColor Cyan
foreach ($a in $AssetsList) {
    Write-Host "Asset URL    : $($a.browser_download_url)" -ForegroundColor Cyan
}
exit 0
