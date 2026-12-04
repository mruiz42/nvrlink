# Build nvrlink.exe in release mode against a prebuilt LGPL FFmpeg and package it with the
# DLLs it needs: dist/nvrlink-<ver>-windows-x86_64.zip
#
# Usage: ci/package.ps1 -FfmpegDir <extracted FFmpeg dir with bin/, include/, lib/> [-Out dist]
param(
    [Parameter(Mandatory = $true)][string]$FfmpegDir,
    [string]$Out = "dist"
)
$ErrorActionPreference = "Stop"

$root = (Resolve-Path "$PSScriptRoot/..").Path
Set-Location $root
$ff = (Resolve-Path $FfmpegDir).Path
New-Item -ItemType Directory -Force $Out | Out-Null
$out = (Resolve-Path $Out).Path

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$env:FFMPEG_DIR = $ff
$env:CARGO_TARGET_DIR = "$root\target\dist"
# Keep local paths (user profile, checkout location) out of the binary.
$env:RUSTFLAGS = "--remap-path-prefix=$root=nvrlink --remap-path-prefix=$($env:USERPROFILE)=~"

cargo build --release --locked -p nvrlink
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$name = "nvrlink-$version-windows-x86_64"
$dir = Join-Path $out $name
Remove-Item -Recurse -Force $dir -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item "$($env:CARGO_TARGET_DIR)\release\nvrlink.exe" $dir
# avcodec also needs swresample in this FFmpeg build.
foreach ($dll in "avcodec-63", "avformat-63", "avutil-61", "swscale-10", "swresample-7") {
    Copy-Item (Join-Path $ff "bin\$dll.dll") $dir
}
Copy-Item LICENSE, README.md, NOTICE.md, CHANGELOG.md, DEVELOPMENT.md $dir
Copy-Item (Join-Path $ff "LICENSE.txt") (Join-Path $dir "FFMPEG-LICENSE.txt")

$zip = Join-Path $out "$name.zip"
Compress-Archive -Force -Path $dir -DestinationPath $zip
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
"$hash  $name.zip" | Out-File -Encoding ascii "$zip.sha256"
Write-Output $zip
