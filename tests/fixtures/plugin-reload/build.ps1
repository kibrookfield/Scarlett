param([string]$OutputDirectory)
$ErrorActionPreference = 'Stop'
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../..'))
if (-not $OutputDirectory) { $OutputDirectory = Join-Path $repo '.build-tools/reload-fixtures' }
$OutputDirectory = [IO.Path]::GetFullPath($OutputDirectory)
New-Item -ItemType Directory -Force -Path $OutputDirectory | Out-Null
if (-not (Get-Command cl.exe -ErrorAction SilentlyContinue)) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
    $install = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $install) { throw 'MSVC C++ x64 tools are required.' }
    Import-Module (Join-Path $install 'Common7/Tools/Microsoft.VisualStudio.DevShell.dll')
    Enter-VsDevShell -VsInstallPath $install -SkipAutomaticLocation -Arch amd64 -HostArch amd64 | Out-Null
}
Push-Location $OutputDirectory
try {
    & cl.exe /nologo /LD /MT /O2 (Join-Path $PSScriptRoot 'helper.cpp') /Fohelper.obj /link /OUT:reload-helper.dll /IMPLIB:reload-helper.lib
    if ($LASTEXITCODE -ne 0) { throw 'Fixture dependency failed to compile.' }
    & lib.exe /nologo /machine:x64 "/DEF:$PSScriptRoot/imports.txt" /OUT:probe-imports.lib
    if ($LASTEXITCODE -ne 0) { throw 'Fixture import library failed to compile.' }
    & cl.exe /nologo /LD /MT /O2 /EHsc /std:c++17 (Join-Path $PSScriptRoot 'title.cpp') /Fotitle.obj /link /OUT:reload_title.dll probe-imports.lib
    if ($LASTEXITCODE -ne 0) { throw 'Synthetic title failed to compile.' }
    foreach ($variant in 1..9) {
        & cl.exe /nologo /LD /MT /O2 /EHsc /std:c++17 "/DRELOAD_VARIANT=$variant" "/I$repo/include" (Join-Path $PSScriptRoot 'payload.cpp') "/Fopayload-$variant.obj" /link "/OUT:payload-$variant.dll" reload-helper.lib
        if ($LASTEXITCODE -ne 0) { throw "Fixture variant $variant failed to compile." }
    }
} finally { Pop-Location }
Write-Output "Fixture DLLs: $OutputDirectory"
