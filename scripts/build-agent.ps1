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

$AndroidJar = Get-ChildItem -Path (Join-Path $SdkRoot "platforms") -Filter "android.jar" -Recurse |
    Sort-Object { $_.Directory.Name } |
    Select-Object -Last 1 -ExpandProperty FullName

$D8Bat = Get-ChildItem -Path (Join-Path $SdkRoot "build-tools") -Filter "d8.bat" -Recurse |
    Sort-Object { $_.Directory.Name } |
    Select-Object -Last 1 -ExpandProperty FullName

if (-not $AndroidJar -or -not $D8Bat) {
    throw "Could not locate android.jar or d8.bat under '$SdkRoot'."
}

$ClassesDir = Join-Path $Root "agent\build\classes"
$OutJar = Join-Path $Root "agent\build\droiddom-agent.jar"
$TmpJar = Join-Path $Root "agent\build\droiddom-agent.tmp.jar"

if (Test-Path $ClassesDir) {
    Remove-Item -Recurse -Force $ClassesDir
}
New-Item -ItemType Directory -Force -Path $ClassesDir | Out-Null

if (Test-Path $TmpJar) {
    Remove-Item -Force $TmpJar
}

$JavaFiles = Get-ChildItem -Path (Join-Path $Root "agent\src") -Recurse -Filter "*.java" | ForEach-Object { $_.FullName }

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
    if (Test-Path $TmpJar) { Remove-Item -Force $TmpJar }
    throw "d8 packaging failed with exit code $LASTEXITCODE"
}

if (-not (Test-Path $TmpJar)) {
    throw "d8 succeeded without producing '$TmpJar'"
}

Move-Item -Force $TmpJar $OutJar

$JarSize = (Get-Item $OutJar).Length
if ($JarSize -le 0) {
    throw "Built jar '$OutJar' is empty"
}
Write-Host "[droiddom] Built $OutJar ($JarSize bytes)"
