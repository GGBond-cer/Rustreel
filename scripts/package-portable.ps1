#Requires -Version 7
<#
.SYNOPSIS
  生成 Rustreel 便携版 ZIP（exe + 4 个 FFmpeg DLL + THIRD_PARTY + LICENSE + README）。
.EXAMPLE
  pwsh -File scripts\package-portable.ps1
  pwsh -File scripts\package-portable.ps1 -ExeDir target\release -Version 1.1.13
#>
param(
    [string]$ExeDir = (Join-Path $PSScriptRoot '..\target\release'),
    [string]$Version = '1.1.13',
    [string]$OutDir = (Join-Path $PSScriptRoot '..\dist')
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$ExeDir = (Resolve-Path $ExeDir).Path
$dlls = @('avutil-60.dll', 'swresample-6.dll', 'avcodec-62.dll', 'avformat-62.dll')

$exe = Join-Path $ExeDir 'Rustreel.exe'
if (-not (Test-Path $exe)) { throw "未找到 $exe，请先 cargo build --release" }
foreach ($d in $dlls) {
    if (-not (Test-Path (Join-Path $ExeDir $d))) { throw "未找到 $d，请先运行 scripts\fetch-ffmpeg.ps1 -OutDir $ExeDir" }
}

$stage = Join-Path $OutDir "Rustreel-$Version"
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Path $stage -Force | Out-Null

Copy-Item $exe $stage
foreach ($d in $dlls) { Copy-Item (Join-Path $ExeDir $d) $stage }
foreach ($f in 'LICENSE', 'README.md') { Copy-Item (Join-Path $root $f) $stage }
Copy-Item (Join-Path $root 'THIRD_PARTY') (Join-Path $stage 'THIRD_PARTY') -Recurse

$zip = Join-Path $OutDir "Rustreel-$Version-win64-portable.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip -CompressionLevel Optimal

$hash = (Get-FileHash $zip -Algorithm SHA256).Hash
Write-Host "OK  $zip"
Write-Host "SHA256 $hash"