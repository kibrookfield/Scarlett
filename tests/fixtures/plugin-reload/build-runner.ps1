param([string]$OutputDirectory)
$ErrorActionPreference = 'Stop'
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../..'))
if (-not $OutputDirectory) { $OutputDirectory = Join-Path $repo 'target/runner-reload-fixtures' }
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
    & lib.exe /nologo /machine:x64 "/DEF:$PSScriptRoot/runner-imports.txt" /OUT:runner-imports.lib
    if ($LASTEXITCODE -ne 0) { throw 'Runner import library failed to compile.' }
    & cl.exe /nologo /c /O2 /GS- /Zl /W4 (Join-Path $PSScriptRoot 'runner-title.cpp') /Forunner-title.obj
    if ($LASTEXITCODE -ne 0) { throw 'Runner title failed to compile.' }
    & link.exe /nologo /MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:RunnerFixtureEntry /NODEFAULTLIB /DYNAMICBASE /FIXED:NO /OUT:runner-title.exe runner-title.obj runner-imports.lib kernel32.lib
    if ($LASTEXITCODE -ne 0) { throw 'Runner title failed to link.' }
    foreach ($variant in 1..3) {
        & cl.exe /nologo /c /O2 /GS- /Zl /W4 "/DRUNNER_VARIANT=$variant" "/I$repo/include" (Join-Path $PSScriptRoot 'runner-payload.cpp') "/Forunner-payload-$variant.obj"
        if ($LASTEXITCODE -ne 0) { throw "Runner payload $variant failed to compile." }
        & link.exe /nologo /DLL /NOENTRY /NODEFAULTLIB /MACHINE:X64 /DYNAMICBASE /FIXED:NO "/OUT:runner-payload-$variant.dll" "runner-payload-$variant.obj"
        if ($LASTEXITCODE -ne 0) { throw "Runner payload $variant failed to link." }
    }
    $files = @('runner-title.exe', 'runner-payload-1.dll', 'runner-payload-2.dll', 'runner-payload-3.dll')
    $manifest = [ordered]@{
        schema = 1
        purpose = 'Actual runner automatic HLE payload reload; no manual polling'
        hle = 'xgameruntime.dll!XGameRuntimeInitialize(void) -> int32'
        expected_values = @(0, 101, 202, 0)
        files = @($files | ForEach-Object {
            $item = Get-Item -LiteralPath $_
            [ordered]@{ name = $_; size = $item.Length; sha256 = (Get-FileHash -LiteralPath $_ -Algorithm SHA256).Hash }
        })
    }
    $manifest | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath fixture-manifest.json -Encoding ascii
} finally { Pop-Location }
Write-Output "Runner fixtures: $OutputDirectory"
