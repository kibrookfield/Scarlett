param([Parameter(Mandatory)][string]$OutputDirectory)
$ErrorActionPreference = 'Stop'
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../..'))
$OutputDirectory = [IO.Path]::GetFullPath($OutputDirectory)
New-Item -ItemType Directory -Force -Path $OutputDirectory | Out-Null
if (-not (Get-Command cl.exe -ErrorAction SilentlyContinue)) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
    $install = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $install) { throw 'MSVC x64 tools are required.' }
    Import-Module (Join-Path $install 'Common7/Tools/Microsoft.VisualStudio.DevShell.dll')
    Enter-VsDevShell -VsInstallPath $install -SkipAutomaticLocation -Arch amd64 -HostArch amd64 | Out-Null
}
Push-Location $OutputDirectory
try {
    & lib.exe /nologo /machine:x64 "/DEF:$PSScriptRoot/runner-physical-imports.def" /OUT:runner-imports.lib
    if ($LASTEXITCODE -ne 0) { throw 'Import library build failed.' }
    & cl.exe /nologo /c /O2 /GS- /Zl /W4 /WX /std:c++17 "/I$repo/native/memory-intercept/include" (Join-Path $PSScriptRoot 'runner-physical-title.cpp') /Forunner-title.obj
    if ($LASTEXITCODE -ne 0) { throw 'Title compile failed.' }
    & link.exe /nologo /MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:ObserverFixtureEntry /NODEFAULTLIB /DYNAMICBASE /FIXED:NO /OUT:runner-title.exe runner-title.obj runner-imports.lib kernel32.lib
    if ($LASTEXITCODE -ne 0) { throw 'Title link failed.' }
} finally { Pop-Location }
