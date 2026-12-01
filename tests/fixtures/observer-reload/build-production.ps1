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
    foreach ($variant in 1..5) {
        & cl.exe /nologo /LD /MT /O2 /EHsc /std:c++17 "/DVARIANT=$variant" "/I$repo/include" "/I$repo/native/memory-intercept/include" (Join-Path $PSScriptRoot 'production-payload.cpp') "/Foproduction-$variant.obj" /link "/OUT:production-$variant.dll"
        if ($LASTEXITCODE -ne 0) { throw "Production-ABI fixture $variant compilation failed." }
    }
} finally { Pop-Location }
