$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
$SdkRoot = if ($env:ANDROID_HOME) {
    $env:ANDROID_HOME
} elseif ($env:ANDROID_SDK_ROOT) {
    $env:ANDROID_SDK_ROOT
} else {
    Join-Path $env:LOCALAPPDATA "Android\Sdk"
}

if (-not (Test-Path $SdkRoot)) {
    throw "Android SDK not found at '$SdkRoot'. Set ANDROID_HOME or ANDROID_SDK_ROOT."
}

function Get-PlatformVersionSortKey([string]$DirName) {
    if ($DirName -match '^android-(\d+)(?:\.(\d+))?(?:-ext(\d+))?(.*)$') {
        $major = [int]$Matches[1]
        $minor = if ($Matches[2]) { [int]$Matches[2] } else { 0 }
        $ext = if ($Matches[3]) { [int]$Matches[3] } else { 0 }
        $isStable = if ([string]::IsNullOrEmpty($Matches[4])) { 1 } else { 0 }
        return [PSCustomObject]@{
            HasNum   = 1
            Major    = $major
            Minor    = $minor
            Ext      = $ext
            IsStable = $isStable
            Raw      = $DirName
        }
    }
    return [PSCustomObject]@{
        HasNum   = 0
        Major    = 0
        Minor    = 0
        Ext      = 0
        IsStable = 0
        Raw      = $DirName
    }
}

function Get-BuildToolsVersionSortKey([string]$DirName) {
    if ($DirName -match '^(\d+)(?:\.(\d+))?(?:\.(\d+))?(.*)$') {
        $major = [int]$Matches[1]
        $minor = if ($Matches[2]) { [int]$Matches[2] } else { 0 }
        $patch = if ($Matches[3]) { [int]$Matches[3] } else { 0 }
        $isStable = if ([string]::IsNullOrEmpty($Matches[4])) { 1 } else { 0 }
        return [PSCustomObject]@{
            HasNum   = 1
            Major    = $major
            Minor    = $minor
            Patch    = $patch
            IsStable = $isStable
            Raw      = $DirName
        }
    }
    return [PSCustomObject]@{
        HasNum   = 0
        Major    = 0
        Minor    = 0
        Patch    = 0
        IsStable = 0
        Raw      = $DirName
    }
}

$PlatformsDir = Join-Path $SdkRoot "platforms"
$AndroidJar = if (Test-Path $PlatformsDir) {
    Get-ChildItem -Path $PlatformsDir -Directory -Filter "android-*" |
        Where-Object { Test-Path (Join-Path $_.FullName "android.jar") } |
        ForEach-Object {
            $k = Get-PlatformVersionSortKey $_.Name
            [PSCustomObject]@{
                FullName = (Join-Path $_.FullName "android.jar")
                HasNum   = $k.HasNum
                Major    = $k.Major
                Minor    = $k.Minor
                Ext      = $k.Ext
                IsStable = $k.IsStable
                Raw      = $k.Raw
            }
        } |
        Sort-Object HasNum, Major, Minor, Ext, IsStable, Raw |
        Select-Object -Last 1 -ExpandProperty FullName
}

$BuildToolsDir = Join-Path $SdkRoot "build-tools"
$D8Bat = if (Test-Path $BuildToolsDir) {
    Get-ChildItem -Path $BuildToolsDir -Directory |
        Where-Object { Test-Path (Join-Path $_.FullName "d8.bat") } |
        ForEach-Object {
            $k = Get-BuildToolsVersionSortKey $_.Name
            [PSCustomObject]@{
                FullName = (Join-Path $_.FullName "d8.bat")
                HasNum   = $k.HasNum
                Major    = $k.Major
                Minor    = $k.Minor
                Patch    = $k.Patch
                IsStable = $k.IsStable
                Raw      = $k.Raw
            }
        } |
        Sort-Object HasNum, Major, Minor, Patch, IsStable, Raw |
        Select-Object -Last 1 -ExpandProperty FullName
}

if (-not $AndroidJar -or -not $D8Bat) {
    throw "Could not locate android.jar or d8.bat under '$SdkRoot'."
}

$BuildDir = Join-Path $Root "agent\build"
$OutJar = Join-Path $BuildDir "droiddom-agent.jar"
New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null

$RunId = "$PID-$([guid]::NewGuid().ToString('N'))"
$WorkDir = Join-Path $BuildDir ".tmp-build-$RunId"
$ClassesDir = Join-Path $WorkDir "classes"
$TmpJar = Join-Path $WorkDir "droiddom-agent.jar"

New-Item -ItemType Directory -Force -Path $ClassesDir | Out-Null

try {
    $JavaFiles = Get-ChildItem -Path (Join-Path $Root "agent\src") -Recurse -Filter "*.java" | ForEach-Object { $_.FullName }
    if ($JavaFiles.Count -eq 0) {
        throw "No Java sources found under '$(Join-Path $Root 'agent\src')'"
    }

    Write-Host "[droiddom] Compiling $($JavaFiles.Count) Java sources against $AndroidJar..."
    & javac --release 11 -encoding UTF-8 -cp $AndroidJar -d $ClassesDir $JavaFiles
    if ($LASTEXITCODE -ne 0) {
        throw "javac compilation failed with exit code $LASTEXITCODE"
    }

    $ClassFiles = Get-ChildItem -Path $ClassesDir -Recurse -Filter "*.class" | ForEach-Object { $_.FullName }
    if ($ClassFiles.Count -eq 0) {
        throw "No .class files produced under '$ClassesDir'"
    }

    Write-Host "[droiddom] Packaging $($ClassFiles.Count) classes with d8 -> droiddom-agent.jar..."
    & $D8Bat --min-api 26 --release --lib $AndroidJar --output $TmpJar $ClassFiles
    if ($LASTEXITCODE -ne 0) {
        throw "d8 packaging failed with exit code $LASTEXITCODE"
    }

    if (-not (Test-Path $TmpJar)) {
        throw "d8 succeeded without producing '$TmpJar'"
    }

    $TmpSize = (Get-Item $TmpJar).Length
    if ($TmpSize -le 0) {
        throw "Built temporary jar '$TmpJar' is empty"
    }

    $Moved = $false
    try {
        [System.IO.File]::Move($TmpJar, $OutJar, $true)
        $Moved = $true
    } catch [System.MissingMethodException] {
        $Moved = $false
    }
    if (-not $Moved) {
        if (Test-Path $OutJar) {
            [System.IO.File]::Replace($TmpJar, $OutJar, $null)
        } else {
            try {
                [System.IO.File]::Move($TmpJar, $OutJar)
            } catch [System.IO.IOException] {
                if (Test-Path $OutJar) {
                    [System.IO.File]::Replace($TmpJar, $OutJar, $null)
                } else {
                    throw
                }
            }
        }
    }

    $JarSize = (Get-Item $OutJar).Length
    if ($JarSize -le 0) {
        throw "Built jar '$OutJar' is empty"
    }
    Write-Host "[droiddom] Built $OutJar ($JarSize bytes)"
} finally {
    if (Test-Path $WorkDir) {
        Remove-Item -Recurse -Force $WorkDir -ErrorAction SilentlyContinue
    }
}
