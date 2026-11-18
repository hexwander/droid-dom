$ErrorActionPreference = "Stop"

$Repo = if ($env:DROIDDOM_REPO) { $env:DROIDDOM_REPO } else { "hexwander/droid-dom" }
$InstallDir = Join-Path $HOME ".droiddom\bin"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

$Arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "aarch64" } else { "x86_64" }
$AssetName = "droiddom-windows-$Arch.zip"
$ReleaseUrl = "https://github.com/$Repo/releases/latest/download/$AssetName"
$ZipPath = Join-Path $env:TEMP $AssetName

Write-Host "Downloading $AssetName from $Repo..."
Invoke-WebRequest -Uri $ReleaseUrl -OutFile $ZipPath -UseBasicParsing
Expand-Archive -Path $ZipPath -DestinationPath $InstallDir -Force
Remove-Item -Force $ZipPath -ErrorAction SilentlyContinue

$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($UserPath -notlike "*$InstallDir*") {
    [Environment]::SetEnvironmentVariable("Path", "$UserPath;$InstallDir", "User")
    $env:Path = "$env:Path;$InstallDir"
    Write-Host "Added $InstallDir to user PATH"
}

$Exe = Join-Path $InstallDir "droiddom.exe"
Write-Host "Installed -> $Exe"
Write-Host ""
Write-Host "Quickstart:"
Write-Host "  droiddom doctor                  # Check ADB and resident daemon latency"
Write-Host "  droiddom --visual connect all    # Configure installed coding agents"
Write-Host "  droiddom live                    # Open transparent desktop overlay"
