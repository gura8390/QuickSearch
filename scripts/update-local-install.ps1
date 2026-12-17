param(
    [string]$Version = '',
    [string]$InstallRoot = '',
    [string]$SourceDir = '',
    [switch]$StopOld,
    [switch]$StartTray
)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
if (-not $SourceDir) { $SourceDir = Join-Path $projectRoot '.build\release' }
$sourceExe = Join-Path $SourceDir 'QuickSearch.exe'
if (-not (Test-Path -LiteralPath $sourceExe)) {
    throw "未找到已构建的极搜可执行文件：$sourceExe"
}
if (-not $Version) {
    $Version = (Get-Item -LiteralPath $sourceExe).VersionInfo.ProductVersion
}
if (-not $Version) { throw '无法确定版本号' }
if (-not $InstallRoot) {
    $InstallRoot = Join-Path $env:LOCALAPPDATA 'Programs\极搜'
}
$InstallRoot = [System.IO.Path]::GetFullPath($InstallRoot).TrimEnd('\')
if (-not (Test-Path -LiteralPath $InstallRoot)) {
    New-Item -ItemType Directory -Force -Path $InstallRoot | Out-Null
}
$installDir = Join-Path $InstallRoot $Version
New-Item -ItemType Directory -Force -Path (Join-Path $installDir 'assets') | Out-Null
$newExe = Join-Path $installDir '极搜.exe'
Copy-Item -LiteralPath $sourceExe -Destination $newExe -Force
$sourceAssets = Join-Path $SourceDir 'assets\app.ico'
if (-not (Test-Path -LiteralPath $sourceAssets)) {
    $sourceAssets = Join-Path $projectRoot 'assets\app.ico'
}
if (Test-Path -LiteralPath $sourceAssets) {
    Copy-Item -LiteralPath $sourceAssets -Destination (Join-Path $installDir 'assets\app.ico') -Force
}
$sourceFont = Join-Path $projectRoot 'assets\FZGWKaiS.ttf'
if (Test-Path -LiteralPath $sourceFont) {
    Copy-Item -LiteralPath $sourceFont -Destination (Join-Path $installDir 'assets\FZGWKaiS.ttf') -Force
}
foreach ($file in @('README.md', 'PREVIEW_UI.md', 'MCP.md', 'PERFORMANCE_REPORT.md', 'CONTENT_SEARCH_STUDY.md', '使用说明.txt', 'LICENSE.txt')) {
    $source = Join-Path $projectRoot $file
    if (Test-Path -LiteralPath $source) {
        Copy-Item -LiteralPath $source -Destination (Join-Path $installDir $file) -Force
    }
}

$shortcutRoots = @(
    (Join-Path $env:APPDATA 'Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar'),
    (Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'),
    (Join-Path $env:PROGRAMDATA 'Microsoft\Windows\Start Menu\Programs'),
    [Environment]::GetFolderPath('Desktop'),
    [Environment]::GetFolderPath('CommonDesktopDirectory')
)
$shell = New-Object -ComObject WScript.Shell
$updated = 0
$prefix = $InstallRoot + '\'
foreach ($root in $shortcutRoots) {
    if (-not (Test-Path -LiteralPath $root)) { continue }
    Get-ChildItem -LiteralPath $root -Recurse -Filter '*.lnk' -ErrorAction SilentlyContinue | ForEach-Object {
        try {
            $shortcut = $shell.CreateShortcut($_.FullName)
            $target = [string]$shortcut.TargetPath
            if (-not $target) { return }
            $fullTarget = [System.IO.Path]::GetFullPath($target)
            if (-not $fullTarget.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase)) { return }
            if ((Split-Path -Leaf $fullTarget) -ne '极搜.exe') { return }
            $shortcut.TargetPath = $newExe
            $shortcut.WorkingDirectory = $installDir
            $shortcut.IconLocation = "$newExe,0"
            $shortcut.Save()
            $updated++
            Write-Output "updated: $($_.FullName) -> $newExe"
        } catch {
            Write-Warning "无法更新快捷方式 $($_.FullName)：$($_.Exception.Message)"
        }
    }
}
Write-Output "install_dir=$installDir"
Write-Output "shortcuts_updated=$updated"

if ($StopOld) {
    $oldProcesses = Get-CimInstance Win32_Process | Where-Object {
        $_.ExecutablePath -and
        $_.ExecutablePath.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase) -and
        $_.ExecutablePath -ne $newExe
    }
    foreach ($process in $oldProcesses) {
        Stop-Process -Id $process.ProcessId -Force -ErrorAction SilentlyContinue
    }
    Start-Sleep -Milliseconds 500
}
if ($StartTray) {
    Start-Process -FilePath $newExe -ArgumentList '--tray'
}
