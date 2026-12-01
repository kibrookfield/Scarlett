param([string]$OutDirectory = (Join-Path $PSScriptRoot '..\..\..\target\engine-diag\crashnow'))
$ErrorActionPreference = 'Stop'

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$installation = & $vswhere -latest -prerelease -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $installation) { throw 'No x64 Visual Studio C++ installation found.' }
$vcvars = Join-Path $installation 'VC\Auxiliary\Build\vcvars64.bat'

New-Item -ItemType Directory -Force -Path $OutDirectory | Out-Null
$source = Join-Path $PSScriptRoot 'crashnow-trigger.cpp'
$dll = Join-Path $OutDirectory 'engine_diag_crashnow.asi'
cmd /c "`"$vcvars`" >nul && cl /nologo /O2 /EHsc /std:c++17 /LD /MT `"$source`" /Fo`"$OutDirectory\\`" /Fe`"$dll`" /link /NOLOGO"
if ($LASTEXITCODE -ne 0) { throw 'crashnow trigger build failed.' }
Get-FileHash -Algorithm SHA256 -LiteralPath $dll
