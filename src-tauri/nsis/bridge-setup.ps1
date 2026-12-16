param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('preinstall', 'postinstall', 'preuninstall', 'postuninstall')]
    [string]$Action,

    [Parameter(Mandatory = $true)]
    [string]$InstDir
)

$ErrorActionPreference = 'SilentlyContinue'

$cleanInstDir = $InstDir.Trim().Trim('"').TrimEnd('\')
if ([string]::IsNullOrWhiteSpace($cleanInstDir)) { exit 0 }
# Guard against drive-root paths (e.g. "D:" after trailing-slash quote escape) before any Remove-Item.
if ($cleanInstDir -match '^[A-Za-z]:$') { exit 0 }
$instPrefix = ($cleanInstDir + '\').ToLowerInvariant()
$guiExe = Join-Path $cleanInstDir 'alpha-mesh-optimizer.exe'
$binDir = Join-Path $cleanInstDir 'bin'
$shimPath = Join-Path $binDir 'mesh-opt-cli.cmd'

function Broadcast-EnvChange {
    try {
        Add-Type -Namespace AlphaOptWin32 -Name NativeMethods -MemberDefinition @"
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true, CharSet = System.Runtime.InteropServices.CharSet.Auto)]
public static extern System.IntPtr SendMessageTimeout(
    System.IntPtr hWnd,
    uint Msg,
    System.UIntPtr wParam,
    string lParam,
    uint fuFlags,
    uint uTimeout,
    out System.UIntPtr lpdwResult
);
"@ -ErrorAction SilentlyContinue | Out-Null
        [System.UIntPtr]$res = [System.UIntPtr]::Zero
        [AlphaOptWin32.NativeMethods]::SendMessageTimeout(
            [System.IntPtr]0xffff,
            0x001A,
            [System.UIntPtr]::Zero,
            'Environment',
            0x0002,
            3000,
            [ref]$res
        ) | Out-Null
    } catch {}
}

function Stop-ScopedProcesses {
    param([string[]]$Names)
    try {
        $procs = Get-CimInstance Win32_Process -ErrorAction SilentlyContinue
        foreach ($p in $procs) {
            if (-not $p.ExecutablePath) { continue }
            $exeLower = $p.ExecutablePath.ToLowerInvariant()
            if (-not $exeLower.StartsWith($instPrefix)) { continue }
            $leaf = [System.IO.Path]::GetFileName($exeLower)
            if ($Names -contains $leaf) {
                Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
            }
        }
    } catch {}
}

function Update-UserPath {
    param(
        [string]$Entry,
        [ValidateSet('add', 'remove')][string]$Mode
    )
    $normEntry = $Entry.Trim().TrimEnd('\')
    if ([string]::IsNullOrWhiteSpace($normEntry)) { return }
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    if (-not $key) {
        $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    }
    if (-not $key) { return }
    try {
        $raw = $key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if ($null -eq $raw) { $raw = '' }
        $parts = @()
        $found = $false
        foreach ($seg in ($raw -split ';')) {
            $trimmed = $seg.Trim()
            if ([string]::IsNullOrWhiteSpace($trimmed)) { continue }
            $cmp = $trimmed.TrimEnd('\')
            if ($cmp.Equals($normEntry, [System.StringComparison]::OrdinalIgnoreCase)) {
                if ($Mode -eq 'add' -and -not $found) {
                    $parts += $normEntry
                }
                $found = $true
            } else {
                $parts += $trimmed
            }
        }
        if ($Mode -eq 'add' -and -not $found) {
            $parts += $normEntry
        }
        $nextVal = ($parts -join ';')
        $key.SetValue('Path', $nextVal, [Microsoft.Win32.RegistryValueKind]::ExpandString)
    } finally {
        $key.Dispose()
    }
    Broadcast-EnvChange
}

function Register-Protocol {
    $scheme = 'Software\Classes\alpha-mesh-opt'
    $hkcu = [Microsoft.Win32.Registry]::CurrentUser
    $kScheme = $hkcu.CreateSubKey($scheme)
    if ($kScheme) {
        $kScheme.SetValue('', 'URL:ALPHA Mesh Optimizer Bridge', [Microsoft.Win32.RegistryValueKind]::String)
        $kScheme.SetValue('URL Protocol', '', [Microsoft.Win32.RegistryValueKind]::String)
        $kScheme.Dispose()
    }
    $kIcon = $hkcu.CreateSubKey("$scheme\DefaultIcon")
    if ($kIcon) {
        $kIcon.SetValue('', "`"$guiExe`",0", [Microsoft.Win32.RegistryValueKind]::String)
        $kIcon.Dispose()
    }
    $kCmd = $hkcu.CreateSubKey("$scheme\shell\open\command")
    if ($kCmd) {
        $kCmd.SetValue('', "`"$guiExe`" --bridge-url `"%1`"", [Microsoft.Win32.RegistryValueKind]::String)
        $kCmd.Dispose()
    }
}

function Unregister-OwnedProtocol {
    $scheme = 'Software\Classes\alpha-mesh-opt'
    $hkcu = [Microsoft.Win32.Registry]::CurrentUser
    $kCmd = $hkcu.OpenSubKey("$scheme\shell\open\command", $false)
    if (-not $kCmd) { return }
    $cmdVal = ''
    try {
        $cmdVal = [string]$kCmd.GetValue('', '')
    } finally {
        $kCmd.Dispose()
    }
    if ($cmdVal.ToLowerInvariant().Contains($instPrefix)) {
        $hkcu.DeleteSubKeyTree($scheme, $false)
    }
}

function Test-AutostartOptedOut {
    $prefPath = 'Software\AlphaCreativeStudio\AlphaMeshOptimizer'
    $kPref = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($prefPath, $false)
    if (-not $kPref) { return $false }
    try {
        $val = $kPref.GetValue('AutostartDisabled', 0)
        return ([int]$val -eq 1)
    } catch {
        return $false
    } finally {
        $kPref.Dispose()
    }
}

function Clear-AutostartOptOut {
    $prefPath = 'Software\AlphaCreativeStudio\AlphaMeshOptimizer'
    $kPref = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($prefPath, $true)
    if (-not $kPref) { return }
    try {
        $kPref.DeleteValue('AutostartDisabled', $false)
    } finally {
        $kPref.Dispose()
    }
}

function Register-Autostart {
    if (Test-AutostartOptedOut) { return }
    $runPath = 'Software\Microsoft\Windows\CurrentVersion\Run'
    $kRun = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($runPath)
    if ($kRun) {
        try {
            $kRun.SetValue('AlphaMeshOptimizer', "`"$guiExe`" --bridge-tray", [Microsoft.Win32.RegistryValueKind]::String)
        } finally {
            $kRun.Dispose()
        }
    }
}

function Unregister-OwnedAutostart {
    $runPath = 'Software\Microsoft\Windows\CurrentVersion\Run'
    $kRun = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($runPath, $true)
    if (-not $kRun) { return }
    try {
        $val = [string]$kRun.GetValue('AlphaMeshOptimizer', '')
        if ($val.ToLowerInvariant().Contains($instPrefix)) {
            $kRun.DeleteValue('AlphaMeshOptimizer', $false)
        }
    } finally {
        $kRun.Dispose()
    }
}

switch ($Action) {
    'preinstall' {
        Stop-ScopedProcesses -Names @('ffmpeg.exe', 'ffprobe.exe', 'mesh-opt-cli.exe', 'alpha-mesh-optimizer.exe')
    }
    'postinstall' {
        New-Item -ItemType Directory -Path $binDir -Force | Out-Null
        $shimBody = "@echo off`r`n`"%~dp0..\mesh-opt-cli.exe`" %*`r`n"
        [System.IO.File]::WriteAllText($shimPath, $shimBody, (New-Object System.Text.UTF8Encoding($false)))
        Update-UserPath -Entry $binDir -Mode 'add'
        Register-Protocol
        Register-Autostart
    }
    'preuninstall' {
        Stop-ScopedProcesses -Names @('ffmpeg.exe', 'ffprobe.exe', 'mesh-opt-cli.exe', 'alpha-mesh-optimizer.exe')
    }
    'postuninstall' {
        Update-UserPath -Entry $binDir -Mode 'remove'
        Unregister-OwnedProtocol
        Unregister-OwnedAutostart
        Clear-AutostartOptOut
        foreach ($extra in @(
            $binDir,
            (Join-Path $cleanInstDir 'binaries'),
            (Join-Path $cleanInstDir 'README-QUICKSTART.txt')
        )) {
            if (Test-Path -LiteralPath $extra) {
                Remove-Item -LiteralPath $extra -Recurse -Force -ErrorAction SilentlyContinue
            }
        }
        if ((Test-Path -LiteralPath $cleanInstDir) -and (@(Get-ChildItem -LiteralPath $cleanInstDir -Force -ErrorAction SilentlyContinue).Count -eq 0)) {
            Remove-Item -LiteralPath $cleanInstDir -Force -ErrorAction SilentlyContinue
        }
    }
}
exit 0
