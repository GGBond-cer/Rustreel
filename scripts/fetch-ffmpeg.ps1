# fetch-ffmpeg.ps1 — 获取钉版官方 FFmpeg LGPL 运行库（Rustreel 解码后端）
#
# 用法（pwsh 7）：
#   .\scripts\fetch-ffmpeg.ps1 -OutDir <exe目录> [-CacheDir <zip留档目录>]
# 例：
#   .\scripts\fetch-ffmpeg.ps1 -OutDir .\target\release
#
# 行为：下载钉版 BtbN win64-lgpl-shared zip → 校验 SHA256 → 只提取
# avutil-60.dll / swresample-6.dll / avcodec-62.dll / avformat-62.dll 到 -OutDir。
# （swresample 是 avcodec 的内部链接依赖，必须随附；Rustreel 不调用它，
#   音频重采样仍走 WASAPI AUTOCONVERTPCM。）
# zip 默认留档在 -CacheDir（默认 %LOCALAPPDATA%\rustreel-ffmpeg-cache），不入库。
# 钉版信息见 THIRD_PARTY/ffmpeg/README.md。

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$OutDir,
    [string]$CacheDir = (Join-Path $env:LOCALAPPDATA 'rustreel-ffmpeg-cache')
)

$ErrorActionPreference = 'Stop'

$ReleaseTag = 'autobuild-2026-12-21-12-44'
$AssetName  = 'ffmpeg-n8.1.4-43-gfc652537fd-win64-lgpl-shared-8.1.zip'
$Url        = "https://github.com/BtbN/FFmpeg-Builds/releases/download/$ReleaseTag/$AssetName"
$ZipSha256  = '0098a4e9d21d84b2fe73c335292f239e980f696ec9c8c481f1a9e6eada57cea2'
$InnerRoot  = 'ffmpeg-n8.1.4-43-gfc652537fd-win64-lgpl-shared-8.1'
$Dlls = @{
    'avutil-60.dll'     = '7e7b2fc95a3c9ed68442b39347ca5a65457b58d82078023ea4105487bd84b4e7'
    'swresample-6.dll'  = 'a15c2f02b897d7b514f075f60d77a188ba0914277ca019a539e63fd7c37a567a'
    'avcodec-62.dll'    = '61d1f978f489259d60ba21b16fa122e4024d83c88a228b8f219a6149f00101a0'
    'avformat-62.dll'   = 'e91646de1697eed532a0ef3d9a59e2d0cb3f059090e04139c7e0c8db359e54b1'
}

New-Item -ItemType Directory -Path $CacheDir -Force | Out-Null
New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
$zipPath = Join-Path $CacheDir $AssetName

if (-not (Test-Path -LiteralPath $zipPath)) {
    Write-Host "下载 $Url"
    & curl.exe -L --retry 3 --connect-timeout 30 -o $zipPath $Url
    if ($LASTEXITCODE -ne 0) { throw "下载失败（curl exit $LASTEXITCODE）。BtbN 会清理旧 release；若 404，请从本地留档 zip 恢复。" }
}

$hash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLower()
if ($hash -ne $ZipSha256) {
    Remove-Item -LiteralPath $zipPath -Force
    throw "zip SHA256 不符：$hash（期望 $ZipSha256）。已删除损坏下载，请重跑。"
}
Write-Host "zip SHA256 OK: $hash"

Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [System.IO.Compression.ZipFile]::OpenRead($zipPath)
try {
    foreach ($name in $Dlls.Keys) {
        $entry = $zip.GetEntry("$InnerRoot/bin/$name")
        if ($null -eq $entry) { throw "zip 内缺少 $InnerRoot/bin/$name" }
        $dest = Join-Path $OutDir $name
        [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $dest, $true)
        $dh = (Get-FileHash -LiteralPath $dest -Algorithm SHA256).Hash.ToLower()
        if ($dh -ne $Dlls[$name]) { throw "$name SHA256 不符：$dh" }
        Write-Host ("{0} -> {1}  ({2:N2} MB, SHA256 OK)" -f $name, $dest, ((Get-Item -LiteralPath $dest).Length / 1MB))
    }
}
finally {
    $zip.Dispose()
}
Write-Host "完成。运行 Rustreel.exe ffverify 可做版本钉扎 + 结构体布局自检。"