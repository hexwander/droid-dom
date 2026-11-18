param(
    [Parameter(Mandatory = $true)]
    [string]$FramesDir,
    [int]$Fps = 16
)

$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
$AssetsDir = Join-Path $Root "docs\assets"
New-Item -ItemType Directory -Force -Path $AssetsDir | Out-Null

$Mp4Out = Join-Path $AssetsDir "droiddom_hero_demo.mp4"
$GifOut = Join-Path $AssetsDir "droiddom_hero_demo.gif"
$Palette = Join-Path $env:TEMP "droiddom_palette.png"

& ffmpeg -y -loglevel error -framerate $Fps -i "$FramesDir\frame_%04d.png" -c:v libx264 -pix_fmt yuv420p -crf 20 -preset slow $Mp4Out
& ffmpeg -y -loglevel error -framerate $Fps -i "$FramesDir\frame_%04d.png" -vf "fps=14,scale=1080:-1:flags=lanczos,palettegen=stats_mode=diff" $Palette
& ffmpeg -y -loglevel error -framerate $Fps -i "$FramesDir\frame_%04d.png" -i $Palette -lavfi "fps=14,scale=1080:-1:flags=lanczos[x];[x][1:v]paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle" $GifOut
Remove-Item -Force $Palette -ErrorAction SilentlyContinue

Get-Item $Mp4Out, $GifOut | Select-Object Name, @{N="SizeMB";E={[math]::Round($_.Length / 1MB, 2)}}
