param(
    [ValidateSet('Release', 'Debug')]
    [string]$Configuration = 'Release',
    [string]$BuildDirectory = '',
    [string]$CMake = 'cmake'
)

$ErrorActionPreference = 'Stop'
if (-not $BuildDirectory) {
    $BuildDirectory = Join-Path $PSScriptRoot '..\..\target\native-memory-intercept'
}
$BuildDirectory = [IO.Path]::GetFullPath($BuildDirectory)
& $CMake -S $PSScriptRoot -B $BuildDirectory -A x64
if ($LASTEXITCODE -ne 0) { throw 'Native configuration failed' }
& $CMake --build $BuildDirectory --config $Configuration
if ($LASTEXITCODE -ne 0) { throw 'Native build failed' }
& $CMake --build $BuildDirectory --config $Configuration --target RUN_TESTS
if ($LASTEXITCODE -ne 0) { throw 'Native harness failed' }
