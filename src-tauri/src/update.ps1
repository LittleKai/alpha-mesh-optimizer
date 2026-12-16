# Self-update helper for ALPHA Mesh Optimizer.
# Inputs come only from AMO_* environment variables set by src-tauri/src/updater.rs
# (never interpolated into the script text). Written to disk with a UTF-8 BOM so
# Windows PowerShell 5.1 reads the Vietnamese strings correctly.
param([Parameter(Mandatory = $true)][ValidateSet('download', 'apply')][string]$Phase)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$kind = if ($env:AMO_KIND) { $env:AMO_KIND.ToLowerInvariant() } else { 'zip' }
$zip = Join-Path $env:AMO_WORK 'update.zip'
$setupExe = Join-Path $env:AMO_WORK 'setup.exe'
$stage = Join-Path $env:AMO_WORK 'extracted'
$log = Join-Path $env:AMO_WORK 'update.log'
function Write-Log($msg) { Add-Content -LiteralPath $log -Value "[$(Get-Date -Format s)] $msg" -Encoding UTF8 }

if ($Phase -eq 'download') {
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        $targetFile = if ($kind -eq 'nsis') { $setupExe } else { $zip }
        Invoke-WebRequest -UseBasicParsing -TimeoutSec 300 -Uri $env:AMO_URL -OutFile $targetFile
        $len = (Get-Item -LiteralPath $targetFile).Length
        if ($len -ne [int64]$env:AMO_SIZE) { throw "Size mismatch: got $len bytes, expected $env:AMO_SIZE." }
        $hash = (Get-FileHash -LiteralPath $targetFile -Algorithm SHA256).Hash
        if ($hash -ne $env:AMO_SHA256) { throw 'SHA-256 mismatch: downloaded package is corrupted or tampered.' }
        if ($kind -ne 'nsis') {
            Expand-Archive -LiteralPath $zip -DestinationPath $stage -Force
            if (-not (Test-Path -LiteralPath (Join-Path $stage $env:AMO_EXE))) { throw "$env:AMO_EXE is missing from the package." }
        }
        exit 0
    } catch {
        Write-Log $_
        [Console]::Error.WriteLine($_.Exception.Message)
        exit 1
    }
}

# apply: wait for the running app to exit, apply NSIS or portable ZIP update, restart.
try {
    Wait-Process -Id ([int]$env:AMO_PID) -Timeout 30 -ErrorAction SilentlyContinue
    if ($kind -eq 'nsis') {
        if (-not (Test-Path -LiteralPath $setupExe)) { throw 'Downloaded installer is missing.' }
        $proc = Start-Process -FilePath $setupExe -ArgumentList @('/S', "/D=$($env:AMO_APP_DIR)") -Wait -PassThru
        if ($proc.ExitCode -ne 0) {
            throw "Trình cài đặt cập nhật thất bại (mã thoát $($proc.ExitCode)). / Installer exited with code $($proc.ExitCode)."
        }
        Start-Process -FilePath (Join-Path $env:AMO_APP_DIR $env:AMO_EXE)
        Remove-Item -LiteralPath $env:AMO_WORK -Recurse -Force -ErrorAction SilentlyContinue
        exit 0
    }
    $done = $false
    $stagedBin = Join-Path $stage 'binaries'
    $dstBin = Join-Path $env:AMO_APP_DIR 'binaries'
    $backupBin = Join-Path $env:AMO_APP_DIR 'binaries.bak'
    $movedBin = $false
    for ($i = 0; $i -lt 10 -and -not $done; $i++) {
        try {
            if (-not $movedBin -and (Test-Path -LiteralPath $stagedBin) -and (Test-Path -LiteralPath $dstBin)) {
                if (Test-Path -LiteralPath $backupBin) {
                    Remove-Item -LiteralPath $backupBin -Recurse -Force
                }
                Move-Item -LiteralPath $dstBin -Destination $backupBin -Force
                $movedBin = $true
            }
            Copy-Item -Path (Join-Path $stage '*') -Destination $env:AMO_APP_DIR -Recurse -Force
            $done = $true
        } catch {
            Write-Log $_
            Start-Sleep -Seconds 1
        }
    }
    if (-not $done) {
        if ($movedBin -and (Test-Path -LiteralPath $backupBin)) {
            Remove-Item -LiteralPath $dstBin -Recurse -Force -ErrorAction SilentlyContinue
            Move-Item -LiteralPath $backupBin -Destination $dstBin -Force -ErrorAction SilentlyContinue
        }
        throw 'Không ghi đè được file ứng dụng (mesh-opt-cli.exe đang chạy hoặc thư mục chỉ đọc). / Could not replace app files.'
    }
    if ($movedBin -and (Test-Path -LiteralPath $backupBin)) {
        Remove-Item -LiteralPath $backupBin -Recurse -Force -ErrorAction SilentlyContinue
    }
    Start-Process -FilePath (Join-Path $env:AMO_APP_DIR $env:AMO_EXE)
    Remove-Item -LiteralPath $env:AMO_WORK -Recurse -Force -ErrorAction SilentlyContinue
    exit 0
} catch {
    Write-Log $_
    Add-Type -AssemblyName PresentationFramework
    [System.Windows.MessageBox]::Show("Cập nhật thất bại / Update failed:`n$($_.Exception.Message)`n`nLog: $log", 'ALPHA Mesh Optimizer') | Out-Null
    $old = Join-Path $env:AMO_APP_DIR $env:AMO_EXE
    if (Test-Path -LiteralPath $old) { Start-Process -FilePath $old }
    exit 1
}
