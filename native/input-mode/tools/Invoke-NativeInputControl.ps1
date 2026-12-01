# SPDX-License-Identifier: GPL-3.0-or-later
param(
    [Parameter(Mandatory)][ValidateRange(1, 2147483647)][int]$GameProcessId,
    [Parameter(Mandatory)][ValidateSet('status', 'enable', 'disable', 'shutdown')][string]$Action,
    [Parameter(Mandatory)][string]$ExpectedExecutablePath,
    [Parameter(Mandatory)][datetimeoffset]$ExpectedStartTimeUtc,
    [Parameter(Mandatory)][string]$OutputPath,
    [string]$ControllerPath = (Join-Path $PSScriptRoot '..\out\native_input_ctl.exe')
)
$ErrorActionPreference = 'Stop'
$process = Get-Process -Id $GameProcessId -ErrorAction Stop
$actualPath = [IO.Path]::GetFullPath($process.Path)
$expectedPath = [IO.Path]::GetFullPath($ExpectedExecutablePath)
if (-not [string]::Equals($actualPath, $expectedPath, [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Target executable identity changed; refusing the control command.'
}
$actualStart = [datetimeoffset]$process.StartTime.ToUniversalTime()
if ($actualStart.UtcDateTime.Ticks -ne $ExpectedStartTimeUtc.UtcDateTime.Ticks) {
    throw 'Target process birth changed; refusing the control command.'
}
$controller = (Resolve-Path -LiteralPath $ControllerPath).ProviderPath
$output = [IO.Path]::GetFullPath($OutputPath)
if (Test-Path -LiteralPath $output) { throw 'Use a new evidence output path.' }
if (-not (Test-Path -LiteralPath ([IO.Path]::GetDirectoryName($output)) -PathType Container)) {
    throw 'Evidence output parent must already exist.'
}
$started = [datetimeoffset]::UtcNow
try {
    $ErrorActionPreference = 'Continue'
    $lines = @(& $controller ([string]$GameProcessId) $Action 2>&1)
    $result = $LASTEXITCODE
} finally {
    $ErrorActionPreference = 'Stop'
}
$record = [ordered]@{
    processId = $GameProcessId
    executable = $actualPath
    processStartUtc = $actualStart.ToString('o')
    controller = $controller
    controllerSha256 = (Get-FileHash -LiteralPath $controller -Algorithm SHA256).Hash
    action = $Action
    startedUtc = $started.ToString('o')
    finishedUtc = [datetimeoffset]::UtcNow.ToString('o')
    exitCode = $result
    output = ($lines | Out-String).TrimEnd()
}
[IO.File]::WriteAllText($output, ($record | ConvertTo-Json -Depth 4), [Text.UTF8Encoding]::new($false))
Write-Output $record.output
exit $result
