# SPDX-License-Identifier: GPL-3.0-or-later
param(
    [switch]$SkipTests,
    [string]$BuildDirectory = (Join-Path $PSScriptRoot '.build'),
    [string]$PackageDirectory = (Join-Path $PSScriptRoot 'out'),
    [string]$LicensePath = (Join-Path $PSScriptRoot 'LICENSE')
)
$ErrorActionPreference = 'Stop'
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
if (-not (Test-Path -LiteralPath $vswhere)) { throw 'Visual Studio C++ build tools are required.' }
$vsArguments = @('-latest', '-products', '*', '-requires', 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64')
$installation = & $vswhere @vsArguments -property installationPath
if (-not $installation) {
    $vsArguments += '-prerelease'
    $installation = & $vswhere @vsArguments -property installationPath
}
if (-not $installation) { throw 'No x64 Visual Studio C++ installation found.' }
$version = & $vswhere @vsArguments -property installationVersion
$generator = if ([version]$version -ge [version]'18.0') { 'Visual Studio 18 2026' } else { 'Visual Studio 17 2022' }
$cmake = Join-Path $installation 'Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe'
if (-not (Test-Path -LiteralPath $cmake)) { $cmake = (Get-Command cmake.exe -ErrorAction Stop).Source }
& $cmake -S $PSScriptRoot -B $BuildDirectory -G $generator -A x64 -T host=x64 "-DCMAKE_GENERATOR_INSTANCE=$installation"
if ($LASTEXITCODE -ne 0) { throw 'Native input CMake configuration failed.' }
& $cmake --build $BuildDirectory --config Release --parallel
if ($LASTEXITCODE -ne 0) { throw 'Native input build failed.' }
if (-not $SkipTests) {
    $ctest = Join-Path (Split-Path $cmake -Parent) 'ctest.exe'
    & $ctest --test-dir $BuildDirectory -C Release --output-on-failure
    if ($LASTEXITCODE -ne 0) { throw 'Native input fixture tests failed.' }
}
if (-not (Test-Path -LiteralPath $LicensePath)) { throw 'Supply the project GPL-3.0 LICENSE with -LicensePath before packaging.' }
$minhookLicense = Join-Path $PSScriptRoot 'vendor\minhook\LICENSE.txt'
if (-not (Test-Path -LiteralPath $minhookLicense)) { throw 'The MinHook license must accompany its vendor sources.' }
New-Item -ItemType Directory -Force -Path $PackageDirectory | Out-Null
$dll = Join-Path $BuildDirectory 'Release\victory_native_input.dll'
Copy-Item -LiteralPath $dll -Destination (Join-Path $PackageDirectory 'victory_native_input.dll')
Copy-Item -LiteralPath $dll -Destination (Join-Path $PackageDirectory 'victory_native_input.asi')
Copy-Item -LiteralPath (Join-Path $BuildDirectory 'Release\victory_native_input.pdb') -Destination $PackageDirectory
Copy-Item -LiteralPath (Join-Path $BuildDirectory 'Release\native_input_ctl.exe') -Destination $PackageDirectory
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'include\native_input.h') -Destination $PackageDirectory
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'README.md') -Destination $PackageDirectory
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'tools\Invoke-NativeInputControl.ps1') -Destination $PackageDirectory
Copy-Item -LiteralPath $LicensePath -Destination (Join-Path $PackageDirectory 'LICENSE')
Copy-Item -LiteralPath $minhookLicense -Destination (Join-Path $PackageDirectory 'MinHook-LICENSE.txt')
Get-FileHash -LiteralPath @((Join-Path $PackageDirectory 'victory_native_input.asi'), (Join-Path $PackageDirectory 'native_input_ctl.exe')) -Algorithm SHA256
Write-Host "Native input package: $PackageDirectory (not deployed or loaded)"
