param(
    [string]$Version = '',
    [string]$OutputRoot = ''
)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
& (Join-Path $PSScriptRoot 'build.ps1') -Task 'build'
$exe = Join-Path $projectRoot '.build\release\QuickSearch.exe'
if (-not (Test-Path -LiteralPath $exe)) { throw '未找到已构建的极搜可执行文件' }
if (-not $Version) {
    $Version = (Get-Item -LiteralPath $exe).VersionInfo.ProductVersion
}
if (-not $OutputRoot) {
    $OutputRoot = Join-Path $projectRoot '.build\package'
}
$OutputRoot = [System.IO.Path]::GetFullPath($OutputRoot)
$name = "极搜-$Version-windows-x64"
$stage = Join-Path $OutputRoot $name
if (Test-Path -LiteralPath $stage) {
    $resolved = (Resolve-Path -LiteralPath $stage).Path
    if (-not $resolved.StartsWith($OutputRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "拒绝清理输出目录之外的路径：$resolved"
    }
    Remove-Item -LiteralPath $resolved -Recurse -Force
}
New-Item -ItemType Directory -Force -Path (Join-Path $stage 'assets') | Out-Null
Copy-Item -LiteralPath $exe -Destination (Join-Path $stage '极搜.exe') -Force
Copy-Item -LiteralPath (Join-Path $projectRoot 'assets\app.ico') -Destination (Join-Path $stage 'assets\app.ico') -Force
$font = Join-Path $projectRoot 'assets\FZGWKaiS.ttf'
if (Test-Path -LiteralPath $font) {
    Copy-Item -LiteralPath $font -Destination (Join-Path $stage 'assets\FZGWKaiS.ttf') -Force
}
foreach ($file in @('README.md', 'PREVIEW_UI.md', 'MCP.md', 'PERFORMANCE_REPORT.md', 'CONTENT_SEARCH_STUDY.md', '使用说明.txt', 'LICENSE.txt')) {
    $source = Join-Path $projectRoot $file
    if (Test-Path -LiteralPath $source) {
        Copy-Item -LiteralPath $source -Destination (Join-Path $stage $file) -Force
    }
}
$zip = Join-Path $OutputRoot "$name.zip"
if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force }
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip -Force
$hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
$checksumFile = "$zip.sha256"
"$hash  $([System.IO.Path]::GetFileName($zip))" | Set-Content -LiteralPath $checksumFile -Encoding utf8
Write-Output "ZIP=$zip"
Write-Output "SHA256=$hash"
Write-Output "CHECKSUM_FILE=$checksumFile"
