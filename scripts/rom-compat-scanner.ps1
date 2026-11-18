param(
    [string]$Serial = "",
    [switch]$All
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
$Jadx = if ($env:JADX_BIN) { $env:JADX_BIN } else { "jadx" }
$MatrixDir = Join-Path $Root "compat-matrix"
New-Item -ItemType Directory -Force -Path $MatrixDir | Out-Null

function Scan-SingleDevice([string]$TargetSerial) {
    $AdbArgs = if ($TargetSerial) { @("-s", $TargetSerial) } else { @() }

    $Model = (& adb @AdbArgs shell getprop ro.product.model).Trim()
    $Brand = (& adb @AdbArgs shell getprop ro.product.brand).Trim()
    $Release = (& adb @AdbArgs shell getprop ro.build.version.release).Trim()
    $Sdk = (& adb @AdbArgs shell getprop ro.build.version.sdk).Trim()
    $Display = (& adb @AdbArgs shell getprop ro.build.display.id).Trim()

    $SafeId = ($Model -replace '[^a-zA-Z0-9_-]', '_') + "_api" + $Sdk
    $WorkDir = Join-Path $MatrixDir "work_$SafeId"
    New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

    Write-Host "[compat-scanner] Pulling framework.jar from $Brand $Model ($TargetSerial, Android $Release / API $Sdk)..."
    & adb @AdbArgs pull /system/framework/framework.jar "$WorkDir\framework.jar" | Out-Null

    $TargetClasses = @(
        "android.app.UiAutomation",
        "android.app.UiAutomationConnection",
        "android.view.accessibility.AccessibilityNodeInfo",
        "android.hardware.input.InputManagerGlobal"
    )

    foreach ($cls in $TargetClasses) {
        & $Jadx --single-class $cls --single-class-output "$WorkDir\src" "$WorkDir\framework.jar" | Out-Null
    }

    $UiAutoSrc = Get-Content "$WorkDir\src\UiAutomation.java" -Raw
    $NodeSrc = Get-Content "$WorkDir\src\AccessibilityNodeInfo.java" -Raw

    $Profile = [ordered]@{
        scannedAt = (Get-Date).ToString("o")
        serialHint = $TargetSerial
        brand = $Brand
        model = $Model
        androidRelease = $Release
        sdkInt = [int]$Sdk
        displayId = $Display
        signatures = [ordered]@{
            uiAutomationLooperCtor = ($UiAutoSrc -match "UiAutomation\(Looper")
            uiAutomationConnectFlags = ($UiAutoSrc -match "connect\(int flags\)")
            getWindowsOnAllDisplays = ($UiAutoSrc -match "getWindowsOnAllDisplays\(")
            flagNotAccessibilityTool = ($UiAutoSrc -match "FLAG_NOT_ACCESSIBILITY_TOOL")
            checkedTriStateInt = ($NodeSrc -match "int getChecked\(" -or $NodeSrc -match "CHECKED_STATE_PARTIAL")
            expandedStateApi = ($NodeSrc -match "EXPANDED_STATE_FULL")
            supplementalDescription = ($NodeSrc -match "mSupplementalDescription")
            fieldRequiredApi = ($NodeSrc -match "BOOLEAN_PROPERTY_FIELD_REQUIRED")
            accessibilityDataSensitive = ($NodeSrc -match "BOOLEAN_PROPERTY_ACCESSIBILITY_DATA_SENSITIVE")
            embeddedUiHostWindowId = ($NodeSrc -match "mEmbeddingHostWindowId")
        }
    }

    $OutJson = Join-Path $MatrixDir "$SafeId.json"
    $Profile | ConvertTo-Json -Depth 5 | Set-Content -Path $OutJson -Encoding UTF8
    Remove-Item -Recurse -Force $WorkDir
    Write-Host "[compat-scanner] Saved signature profile -> $OutJson"
}

if ($All) {
    $Serials = (& adb devices | Select-Object -Skip 1 | ForEach-Object { ($_ -split '\s+')[0] } | Where-Object { $_ })
    foreach ($s in $Serials) {
        Scan-SingleDevice $s
    }
} else {
    Scan-SingleDevice $Serial
}

$Exe = Join-Path $Root "target\release\droiddom.exe"
if (Test-Path $Exe) {
    & $Exe fleet compat-report --dir $MatrixDir
}
