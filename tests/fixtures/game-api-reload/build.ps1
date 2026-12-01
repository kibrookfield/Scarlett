param([string]$OutputDirectory)
$ErrorActionPreference = 'Stop'
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../..'))
if (-not $OutputDirectory) { $OutputDirectory = Join-Path $repo 'target/game-api-reload' }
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
    foreach ($generation in 1..2) {
        $stem = "game-api-$generation"
        & cl.exe /nologo /c /O2 /GS- /Zl /W4 "/DGAME_API_GENERATION=$generation" "/I$repo/include" (Join-Path $PSScriptRoot 'payload.cpp') "/Fo$stem.obj"
        if ($LASTEXITCODE -ne 0) { throw "Game API generation $generation failed to compile." }
        & link.exe /nologo /DLL /NOENTRY /NODEFAULTLIB /MACHINE:X64 /DYNAMICBASE /FIXED:NO /NXCOMPAT "/OUT:$stem.dll" "$stem.obj" kernel32.lib
        if ($LASTEXITCODE -ne 0) { throw "Game API generation $generation failed to link." }
    }
    $manifest = [ordered]@{
        schema = 1
        purpose = 'Forwarding-only game HLE reload proof; no observer code replacement'
        hle = 'xmem.dll!XMemMapPhysicalPages(void*, size_t, const size_t*) -> void*'
        query = 'Private state only; no I/O, threads, registration or external side effects'
        consumption = 'One VD_GAME_API_RELOAD generation marker after the first completed baseline call'
        payload_source_sha256 = (Get-FileHash -LiteralPath (Join-Path $PSScriptRoot 'payload.cpp') -Algorithm SHA256).Hash
        header_sha256 = (Get-FileHash -LiteralPath (Join-Path $repo 'include/victory-plugin-reload.h') -Algorithm SHA256).Hash
        files = @(1..2 | ForEach-Object {
            $item = Get-Item -LiteralPath "game-api-$_.dll"
            [ordered]@{ generation = $_; name = $item.Name; size = $item.Length; sha256 = (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash }
        })
    }
    $manifest | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath fixture-manifest.json -Encoding ascii
} finally { Pop-Location }
Write-Output "Game API fixtures: $OutputDirectory"
