$ErrorActionPreference = "Stop"

try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
    # Ignore on modern .NET runtimes where TLS 1.2/1.3 is system-managed
}

function Ensure-Win32InteropType {
    if ("DroidDomWin32InstallerInterop" -as [type]) {
        return $true
    }
    try {
        Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public static class DroidDomWin32InstallerInterop {
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool IsWow64Process2(IntPtr hProcess, out ushort pProcessMachine, out ushort pNativeMachine);

    [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    public static extern IntPtr SendMessageTimeoutW(
        IntPtr hWnd,
        uint Msg,
        UIntPtr wParam,
        string lParam,
        uint fuFlags,
        uint uTimeout,
        out UIntPtr lpdwResult
    );
}
"@ -ErrorAction Stop
        return $true
    } catch {
        return $false
    }
}

function Resolve-NativeWindowsArch {
    if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64" -or $env:PROCESSOR_ARCHITEW6432 -eq "ARM64") {
        return "aarch64"
    }
    try {
        $osArch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
        if ($osArch -eq "Arm64") {
            return "aarch64"
        }
    } catch {
        # Fall through to Win32 IsWow64Process2 probe on older/emulated .NET Framework runtimes
    }
    if (Ensure-Win32InteropType) {
        try {
            [uint16]$procMachine = 0
            [uint16]$nativeMachine = 0
            $hProc = [System.Diagnostics.Process]::GetCurrentProcess().Handle
            if ([DroidDomWin32InstallerInterop]::IsWow64Process2($hProc, [ref]$procMachine, [ref]$nativeMachine)) {
                # 0xAA64 = IMAGE_FILE_MACHINE_ARM64
                if ($nativeMachine -eq 0xAA64) {
                    return "aarch64"
                }
            }
        } catch {
            # Ignore if running on older Windows builds without IsWow64Process2
        }
    }
    return "x86_64"
}

function Broadcast-EnvironmentSettingChange {
    if (-not (Ensure-Win32InteropType)) {
        return
    }
    try {
        $hwndBroadcast = [IntPtr]0xffff
        [uint32]$wmSettingChange = 0x001A
        [uint32]$smtoAbortIfHung = 0x0002
        $result = [UIntPtr]::Zero
        [void][DroidDomWin32InstallerInterop]::SendMessageTimeoutW(
            $hwndBroadcast,
            $wmSettingChange,
            [UIntPtr]::Zero,
            "Environment",
            $smtoAbortIfHung,
            5000,
            [ref]$result
        )
    } catch {
        # Best-effort notification for Explorer and terminal shells
    }
}

function Remove-StaleOldBinaries {
    param([Parameter(Mandatory = $true)][string]$Directory)
    try {
        $staleFiles = Get-ChildItem -LiteralPath $Directory -Filter "*.old.*" -File -ErrorAction SilentlyContinue
        foreach ($f in $staleFiles) {
            try {
                [System.IO.File]::Delete($f.FullName)
            } catch {
                # Still held by a running process; leave untouched until next update
            }
        }
    } catch {
        # Ignore cleanup enumeration errors
    }
}

function Install-StagedFileBatch {
    param(
        [Parameter(Mandatory = $true)][array]$Items,
        [Parameter(Mandatory = $true)][string]$InstallDir,
        [Parameter(Mandatory = $true)][string]$Tag
    )

    Remove-StaleOldBinaries -Directory $InstallDir

    $stagedEntries = [System.Collections.Generic.List[hashtable]]::new()
    try {
        # Phase 1: Stage EVERY target file inside $InstallDir before mutating any installed file
        foreach ($item in $Items) {
            $src = [string]$item.SourcePath
            $dest = [string]$item.DestPath
            $leaf = Split-Path -Leaf $dest
            $staged = Join-Path $InstallDir ".$leaf.$Tag.staged"
            Copy-Item -LiteralPath $src -Destination $staged -Force
            $stagedEntries.Add(@{
                SourcePath = $src
                DestPath   = $dest
                Leaf       = $leaf
                StagedPath = $staged
            })
        }
    } catch {
        foreach ($s in $stagedEntries) {
            Remove-Item -LiteralPath $s.StagedPath -Force -ErrorAction SilentlyContinue
        }
        throw
    }

    # Phase 2: Transactionally swap all staged files into place (renaming aside existing binaries as *.old.<pid>)
    $committed = [System.Collections.Generic.List[hashtable]]::new()
    try {
        foreach ($entry in $stagedEntries) {
            $dest = $entry.DestPath
            $staged = $entry.StagedPath
            $leaf = $entry.Leaf
            $aside = $null

            if ([System.IO.File]::Exists($dest)) {
                $aside = "$dest.old.$PID"
                if ([System.IO.File]::Exists($aside)) {
                    $aside = "$dest.old.$PID.$Tag"
                }
                try {
                    [System.IO.File]::Move($dest, $aside)
                } catch {
                    throw [System.IO.IOException]::new(
                        "Cannot update '$leaf' at '$dest' because it is exclusively locked by another process ($($_.Exception.Message)). Close running 'droiddom live' / MCP sessions (or run 'droiddom fleet stop-all' and 'adb kill-server'), then re-run install.ps1. Existing installation was rolled back cleanly.",
                        $_.Exception
                    )
                }
            }

            try {
                [System.IO.File]::Move($staged, $dest)
            } catch {
                if ($null -ne $aside -and [System.IO.File]::Exists($aside) -and -not [System.IO.File]::Exists($dest)) {
                    try { [System.IO.File]::Move($aside, $dest) } catch {}
                }
                throw [System.IO.IOException]::new(
                    "Cannot place updated '$leaf' into '$dest' ($($_.Exception.Message)). Close running 'droiddom live' / MCP sessions (or run 'droiddom fleet stop-all' and 'adb kill-server'), then re-run install.ps1. Existing installation was rolled back cleanly.",
                    $_.Exception
                )
            }

            $committed.Add(@{
                DestPath = $dest
                Aside    = $aside
                Leaf     = $leaf
            })
        }
    } catch {
        # Roll back already-swapped files in reverse order so we NEVER leave a half-updated install
        for ($idx = $committed.Count - 1; $idx -ge 0; $idx--) {
            $c = $committed[$idx]
            try {
                if ([System.IO.File]::Exists($c.DestPath)) {
                    [System.IO.File]::Delete($c.DestPath)
                }
            } catch {}
            if ($null -ne $c.Aside -and [System.IO.File]::Exists($c.Aside)) {
                try {
                    [System.IO.File]::Move($c.Aside, $c.DestPath)
                } catch {}
            }
        }
        foreach ($s in $stagedEntries) {
            Remove-Item -LiteralPath $s.StagedPath -Force -ErrorAction SilentlyContinue
        }
        throw
    }

    # Phase 3: Remove aside backups when unlocked; keep *.old.<pid> aside when still mapped by a running process
    $lockedInUse = [System.Collections.Generic.List[string]]::new()
    foreach ($c in $committed) {
        if ($null -ne $c.Aside -and [System.IO.File]::Exists($c.Aside)) {
            try {
                [System.IO.File]::Delete($c.Aside)
            } catch {
                $lockedInUse.Add($c.Leaf)
            }
        }
    }
    return ,$lockedInUse.ToArray()
}

function Test-PathEntryPresent {
    param([string]$PathList, [string]$Entry)
    if ([string]::IsNullOrWhiteSpace($PathList) -or [string]::IsNullOrWhiteSpace($Entry)) {
        return $false
    }
    $normTarget = $Entry.Trim().TrimEnd('\')
    foreach ($item in ($PathList -split ';')) {
        $trimmed = $item.Trim()
        if (-not $trimmed) { continue }
        if ($trimmed.TrimEnd('\').Equals($normTarget, [System.StringComparison]::OrdinalIgnoreCase)) {
            return $true
        }
        $expanded = [Environment]::ExpandEnvironmentVariables($trimmed).Trim().TrimEnd('\')
        if ($expanded.Equals($normTarget, [System.StringComparison]::OrdinalIgnoreCase)) {
            return $true
        }
    }
    return $false
}

function Add-UserPathPreservingExpandSz {
    param([Parameter(Mandatory = $true)][string]$Entry)
    $envKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
    if ($null -eq $envKey) {
        throw "Could not open HKCU:\Environment registry key for writing."
    }
    try {
        $rawObj = $envKey.GetValue("Path", $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $rawUserPath = if ($null -eq $rawObj) { "" } else { [string]$rawObj }
        if (Test-PathEntryPresent -PathList $rawUserPath -Entry $Entry) {
            return $false
        }
        $targetKind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        if ($null -ne $rawObj) {
            try {
                $existingKind = $envKey.GetValueKind("Path")
                if ($existingKind -eq [Microsoft.Win32.RegistryValueKind]::String -and -not $rawUserPath.Contains('%') -and -not $Entry.Contains('%')) {
                    # Upgrade to REG_EXPAND_SZ by default? No: Windows standard for HKCU\Environment\Path is REG_EXPAND_SZ;
                    # always writing REG_EXPAND_SZ preserves both existing and future %VAR% tokens safely.
                    $targetKind = [Microsoft.Win32.RegistryValueKind]::ExpandString
                }
            } catch {
                $targetKind = [Microsoft.Win32.RegistryValueKind]::ExpandString
            }
        }
        $trimmedExisting = $rawUserPath.TrimEnd()
        $newUserPath = if ([string]::IsNullOrWhiteSpace($trimmedExisting)) {
            $Entry
        } elseif ($trimmedExisting.EndsWith(';')) {
            "$trimmedExisting$Entry"
        } else {
            "$rawUserPath;$Entry"
        }
        $envKey.SetValue("Path", $newUserPath, $targetKind)
        Broadcast-EnvironmentSettingChange
        return $true
    } finally {
        $envKey.Dispose()
    }
}

$Repo = if ($env:DROIDDOM_REPO) { $env:DROIDDOM_REPO } else { "hexwander/droid-dom" }
$Version = if ($env:DROIDDOM_VERSION) { $env:DROIDDOM_VERSION } else { "latest" }
$InstallDir = Join-Path $HOME ".droiddom\bin"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

$Arch = Resolve-NativeWindowsArch
$AssetName = "droiddom-windows-$Arch.zip"
$BaseUrl = if ($Version -eq "latest") {
    "https://github.com/$Repo/releases/latest/download"
} else {
    "https://github.com/$Repo/releases/download/$Version"
}
$ReleaseUrl = "$BaseUrl/$AssetName"
$SumsUrl = "$BaseUrl/SHA256SUMS.txt"

$RunId = [Guid]::NewGuid().ToString("N")
$StageDir = Join-Path ([System.IO.Path]::GetTempPath()) "droiddom-install-$RunId"
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null
$LockedRenamedFiles = @()

try {
    $ZipPath = Join-Path $StageDir $AssetName
    $SumsPath = Join-Path $StageDir "SHA256SUMS.txt"
    $ExtractDir = Join-Path $StageDir "extract"
    New-Item -ItemType Directory -Force -Path $ExtractDir | Out-Null

    Write-Host "Downloading $AssetName from $Repo ($Version)..."
    Invoke-WebRequest -Uri $ReleaseUrl -OutFile $ZipPath -UseBasicParsing

    if ($env:DROIDDOM_SKIP_CHECKSUM -ne "1") {
        Write-Host "Verifying SHA-256 against SHA256SUMS.txt..."
        Invoke-WebRequest -Uri $SumsUrl -OutFile $SumsPath -UseBasicParsing
        $ExpectedSha = $null
        foreach ($line in (Get-Content -Path $SumsPath)) {
            $trimmed = $line.Trim()
            if (-not $trimmed) { continue }
            $parts = $trimmed -split '\s+', 2
            if ($parts.Length -eq 2) {
                $fileToken = $parts[1].Trim().TrimStart('*')
                if ($fileToken.StartsWith("./")) { $fileToken = $fileToken.Substring(2) }
                if ($fileToken.Equals($AssetName, [System.StringComparison]::OrdinalIgnoreCase)) {
                    $ExpectedSha = $parts[0].Trim().ToLowerInvariant()
                    break
                }
            }
        }
        if (-not $ExpectedSha) {
            throw "Asset '$AssetName' was not listed in SHA256SUMS.txt; refusing unverified installation."
        }
        $ActualSha = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($ActualSha -ne $ExpectedSha) {
            throw "SHA-256 mismatch for $AssetName! Expected: $ExpectedSha | Actual: $ActualSha"
        }
        Write-Host "Verified SHA-256 ($ActualSha)"
    }

    Expand-Archive -Path $ZipPath -DestinationPath $ExtractDir -Force

    $ExtractedExe = Join-Path $ExtractDir "droiddom.exe"
    if (-not (Test-Path $ExtractedExe)) {
        throw "Extracted archive is missing droiddom.exe"
    }

    $BatchItems = [System.Collections.Generic.List[hashtable]]::new()
    $BatchItems.Add(@{
        SourcePath = $ExtractedExe
        DestPath   = (Join-Path $InstallDir "droiddom.exe")
    })

    $AdbMembers = @("adb.exe", "AdbWinApi.dll", "AdbWinUsbApi.dll")
    $AllAdbPresent = $true
    foreach ($f in $AdbMembers) {
        if (-not (Test-Path (Join-Path $ExtractDir $f))) {
            $AllAdbPresent = $false
            break
        }
    }
    if ($AllAdbPresent) {
        foreach ($f in $AdbMembers) {
            $BatchItems.Add(@{
                SourcePath = (Join-Path $ExtractDir $f)
                DestPath   = (Join-Path $InstallDir $f)
            })
        }
    }

    foreach ($extra in @("ADB-NOTICE.txt", "SKILL.md", "README.md", "LICENSE")) {
        $srcExtra = Join-Path $ExtractDir $extra
        if (Test-Path $srcExtra) {
            $BatchItems.Add(@{
                SourcePath = $srcExtra
                DestPath   = (Join-Path $InstallDir $extra)
            })
        }
    }

    $LockedRenamedFiles = Install-StagedFileBatch -Items $BatchItems.ToArray() -InstallDir $InstallDir -Tag $RunId
} finally {
    Remove-Item -Recurse -Force $StageDir -ErrorAction SilentlyContinue
}

if (Add-UserPathPreservingExpandSz -Entry $InstallDir) {
    Write-Host "Added $InstallDir to User PATH (preserved REG_EXPAND_SZ & broadcast WM_SETTINGCHANGE)"
}
if (-not (Test-PathEntryPresent -PathList $env:Path -Entry $InstallDir)) {
    $env:Path = if ([string]::IsNullOrWhiteSpace($env:Path)) { $InstallDir } else { "$env:Path;$InstallDir" }
    Write-Host "Added $InstallDir to current session PATH"
}

$Exe = Join-Path $InstallDir "droiddom.exe"
$BundledAdb = Join-Path $InstallDir "adb.exe"
$BundledWinApi = Join-Path $InstallDir "AdbWinApi.dll"
$BundledWinUsb = Join-Path $InstallDir "AdbWinUsbApi.dll"
Write-Host "Installed -> $Exe ($Arch)"
if ((Test-Path $BundledAdb) -and (Test-Path $BundledWinApi) -and (Test-Path $BundledWinUsb)) {
    Write-Host "Bundled ADB -> $BundledAdb (automatic fallback; system/SDK ADB takes priority if installed)"
} else {
    Write-Host "ADB fallback -> run '& `"$Exe`" setup-adb' if Android Platform-Tools is not installed"
}
if ($LockedRenamedFiles -and $LockedRenamedFiles.Count -gt 0) {
    Write-Warning ("Running binary lock detected for [{0}]: previous in-use file(s) were renamed aside (*.old.{1}) and updated binaries are now in place. Restart any running 'droiddom live' window, MCP agent host, or 'adb' server ('adb kill-server') so active sessions load the new version." -f ($LockedRenamedFiles -join ", "), $PID)
}
Write-Host ""
Write-Host "Verify right now:"
Write-Host "  & `"$Exe`" doctor --host-only"
Write-Host ""
Write-Host "Quickstart:"
Write-Host "  droiddom doctor --host-only      # Verify resolved ADB without needing a phone attached"
Write-Host "  droiddom doctor                  # Full ADB + device daemon readiness check"
Write-Host "  droiddom setup-adb               # Download or refresh managed Platform-Tools if needed"
Write-Host "  droiddom --visual connect all    # Writes SKILL.md + managed MCP configs (prints manual claude mcp add for Claude Code)"
Write-Host "  droiddom live                    # Open transparent desktop overlay"
