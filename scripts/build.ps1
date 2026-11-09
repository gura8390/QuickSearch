param([ValidateSet('build','test','check','clippy')][string]$Task='build', [switch]$DebugBuild,[string]$SdkLibraryRoot,[string]$VisualStudioRoot,[switch]$ProfileSymbols)
$ErrorActionPreference='Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
if(-not $VisualStudioRoot){
    $vswhere=Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if(Test-Path -LiteralPath $vswhere){$VisualStudioRoot=&$vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath|Select-Object -First 1}
    if(-not $VisualStudioRoot -and (Test-Path -LiteralPath 'C:\BuildTools\VC\Auxiliary\Build\vcvars64.bat')){$VisualStudioRoot='C:\BuildTools'}
}
if(-not $VisualStudioRoot){throw '未找到 MSVC C++ 构建工具，请指定 -VisualStudioRoot。'}
$vcvars = Join-Path $VisualStudioRoot 'VC\Auxiliary\Build\vcvars64.bat'
$compilerEnvironment = & cmd.exe /d /c "`"$vcvars`" >nul && set"
foreach ($environmentLine in $compilerEnvironment) {
    if ($environmentLine -match '^([^=]+)=(.*)$') { [Environment]::SetEnvironmentVariable($matches[1],$matches[2],'Process') }
}
$sdkHint=Join-Path $projectRoot '.build\sdk-library-root.txt'
if(-not $SdkLibraryRoot -and $env:WindowsSdkDir){
    $standardSdk=Join-Path $env:WindowsSdkDir ('Lib\'+$env:WindowsSDKLibVersion.TrimEnd('\'))
    if(Test-Path -LiteralPath (Join-Path $standardSdk 'um\x64\kernel32.lib')){$SdkLibraryRoot=$standardSdk}
}
if(-not $SdkLibraryRoot -and (Test-Path -LiteralPath $sdkHint)){$SdkLibraryRoot=(Get-Content -LiteralPath $sdkHint -Raw).Trim()}
if(-not $SdkLibraryRoot){throw '未找到 Windows SDK 库，请指定 -SdkLibraryRoot（包含 um\x64 和 ucrt\x64 的目录）。'}
$sdkRoot=(Resolve-Path -LiteralPath $SdkLibraryRoot).Path
if (-not (Test-Path -LiteralPath "$sdkRoot\um\x64\kernel32.lib") -or -not (Test-Path -LiteralPath "$sdkRoot\ucrt\x64\ucrt.lib")) { throw 'SDK 目录必须同时含 kernel32.lib 和 ucrt.lib。' }
New-Item -ItemType Directory -Path (Split-Path -Parent $sdkHint) -Force|Out-Null
Set-Content -LiteralPath $sdkHint -Value $sdkRoot -Encoding utf8
$rcCommand=Get-Command rc.exe -CommandType Application -ErrorAction SilentlyContinue
$rcPath=if($rcCommand){Split-Path -Parent $rcCommand.Source}else{Get-ChildItem -Path (Join-Path $env:USERPROFILE '.nuget\packages\microsoft.windows.sdk.buildtools\*\bin\*\x64\rc.exe') | Select-Object -Last 1 -ExpandProperty DirectoryName}
if (-not $rcPath) { throw '未找到 Windows SDK 资源编译器。' }
$env:PATH = (Join-Path $env:USERPROFILE '.cargo\bin') + ';' + $rcPath + ';' + $env:PATH
$env:LIB = "$sdkRoot\um\x64;$sdkRoot\ucrt\x64;$env:LIB"
$symbolEnvironment=[ordered]@{}
foreach($name in @('CARGO_PROFILE_RELEASE_DEBUG','CARGO_PROFILE_RELEASE_STRIP','RUSTFLAGS','CARGO_TARGET_DIR')){$symbolEnvironment[$name]=[Environment]::GetEnvironmentVariable($name,'Process')}
$env:CARGO_TARGET_DIR = Join-Path $projectRoot $(if($ProfileSymbols){'.build-symbols'}else{'.build'})
if($ProfileSymbols){
    $env:CARGO_PROFILE_RELEASE_DEBUG='2'
    $env:CARGO_PROFILE_RELEASE_STRIP='none'
    $env:RUSTFLAGS=($env:RUSTFLAGS+' -Cforce-frame-pointers=yes').Trim()
}
Push-Location -LiteralPath $projectRoot
try {
    $cargoArguments = @($Task)
    if (-not $DebugBuild) { $cargoArguments += '--release' }
    if (Test-Path -LiteralPath (Join-Path $projectRoot 'Cargo.lock')) { $cargoArguments += '--locked' }
    if ($Task -eq 'clippy') { $cargoArguments += @('--all-targets','--','-D','warnings') }
    & cargo @cargoArguments
    if ($LASTEXITCODE -ne 0) { throw "Rust $Task 失败，退出码 $LASTEXITCODE" }
} finally {
    Pop-Location
    if($ProfileSymbols){foreach($name in $symbolEnvironment.Keys){[Environment]::SetEnvironmentVariable($name,$symbolEnvironment[$name],'Process')}}
}
