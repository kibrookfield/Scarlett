#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$ObserverDll,
    [Parameter(Mandatory)][ValidatePattern('^[A-Fa-f0-9]{64}$')][string]$ExpectedObserverSha256,
    [Parameter(Mandatory)][string]$EvidenceDirectory,
    [ValidateRange(5, 120)][int]$TimeoutSeconds = 45
)

$ErrorActionPreference = 'Stop'
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../..'))
$observer = (Resolve-Path -LiteralPath $ObserverDll).ProviderPath
$evidence = [IO.Path]::GetFullPath($EvidenceDirectory)
if (Test-Path -LiteralPath $evidence) { throw 'Evidence directory must be new.' }
if ((Get-FileHash -LiteralPath $observer -Algorithm SHA256).Hash -ine $ExpectedObserverSha256) {
    throw 'Observer does not match the pinned SHA-256.'
}
$null = New-Item -ItemType Directory -Path $evidence
$sources = @(
    'crates/victory-gpu/src/intercept.rs',
    'native/memory-intercept/src/vd_intercept.cpp',
    'native/memory-intercept/include/vd_intercept.h',
    'crates/victory-loader/src/plugins.rs',
    'crates/victory-loader/src/reload.rs',
    'crates/victory-hle/src/registry.rs',
    'crates/victory-hle/src/lib.rs',
    'crates/victory-hle/src/observer_processing.rs',
    'crates/victory-hle/tests/observer_production_auto.rs',
    'tests/fixtures/observer-reload/common.rs',
    'tests/fixtures/observer-reload/production-payload.cpp',
    'tests/fixtures/observer-reload/build-production.ps1',
    'tests/fixtures/observer-reload/run-production-auto.ps1'
)
function Get-SourceHashes {
    $result = [ordered]@{}
    foreach ($relative in $sources) {
        $result[$relative] = (Get-FileHash -LiteralPath (Join-Path $repo $relative) -Algorithm SHA256).Hash
    }
    return $result
}
$encoding = [Text.UTF8Encoding]::new($false)
function Write-Json($path, $value) {
    [IO.File]::WriteAllText($path, (ConvertTo-Json -InputObject $value -Depth 10), $encoding)
}
$before = Get-SourceHashes
Write-Json (Join-Path $evidence 'source-before.json') $before
$fixtures = Join-Path $evidence 'fixtures'
& (Join-Path $PSScriptRoot 'build-production.ps1') -OutputDirectory $fixtures *> (Join-Path $evidence 'native-build.log')
$target = Join-Path $evidence 'cargo-target'
$oldTarget = $env:CARGO_TARGET_DIR
try {
    $env:CARGO_TARGET_DIR = $target
    Push-Location $repo
    try {
        & cargo test --offline -p victory-hle --test observer_production_auto --no-run *> (Join-Path $evidence 'cargo-build.log')
        if ($LASTEXITCODE -ne 0) { throw 'Host compilation failed; see cargo-build.log.' }
    } finally { Pop-Location }
} finally { $env:CARGO_TARGET_DIR = $oldTarget }
$after = Get-SourceHashes
Write-Json (Join-Path $evidence 'source-after.json') $after
foreach ($key in $before.Keys) {
    if ($before[$key] -ne $after[$key]) { throw "Source changed during build: $key" }
}
$hosts = @(Get-ChildItem -LiteralPath (Join-Path $target 'debug/deps') -Filter 'observer_production_auto-*.exe')
if ($hosts.Count -ne 1) { throw 'Expected exactly one host executable in fresh target.' }
$test = $hosts[0].FullName
$inputs = [ordered]@{ host = (Get-FileHash -LiteralPath $test -Algorithm SHA256).Hash; observer = (Get-FileHash -LiteralPath $observer -Algorithm SHA256).Hash }
foreach ($variant in 1..5) {
    $inputs["v$variant"] = (Get-FileHash -LiteralPath (Join-Path $fixtures "production-$variant.dll") -Algorithm SHA256).Hash
}
if ($inputs.observer -ine $ExpectedObserverSha256) { throw 'Observer changed during build.' }
$psi = [Diagnostics.ProcessStartInfo]::new()
$psi.FileName = $test
$psi.ArgumentList.Add('--ignored')
$psi.ArgumentList.Add('--test-threads=1')
$psi.ArgumentList.Add('--nocapture')
$psi.UseShellExecute = $false
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
$psi.CreateNoWindow = $true
$psi.Environment['VIDISCRETE_INTERCEPT_DLL'] = $observer
$psi.Environment['VIDISCRETE_INTERCEPT_MODE'] = 'metadata'
$psi.Environment['VICTORY_PLUGIN_RELOAD'] = '1'
$psi.Environment['OBSERVER_PRODUCTION_FIXTURES'] = $fixtures
foreach ($variant in 1, 2, 5) { $psi.Environment["OBSERVER_PRODUCTION_V${variant}_IMAGE_ID"] = $inputs["v$variant"] }
$child = $null
$completed = $false
try {
    $child = [Diagnostics.Process]::Start($psi)
    $pidValue = $child.Id
    $birth = $child.StartTime.ToUniversalTime().ToString('o')
    $stdout = $child.StandardOutput.ReadToEndAsync()
    $stderr = $child.StandardError.ReadToEndAsync()
    $completed = $child.WaitForExit($TimeoutSeconds * 1000)
    if (-not $completed) { $child.Kill(); if (-not $child.WaitForExit(5000)) { throw 'Owned host termination unconfirmed.' } }
    $output = $stdout.GetAwaiter().GetResult()
    $errorText = $stderr.GetAwaiter().GetResult()
} finally {
    if ($child -and -not $child.HasExited) { $child.Kill(); if (-not $child.WaitForExit(5000)) { throw 'Owned host cleanup unconfirmed.' } }
}
[IO.File]::WriteAllText((Join-Path $evidence 'stdout.txt'), $output, $encoding)
[IO.File]::WriteAllText((Join-Path $evidence 'stderr.txt'), $errorText, $encoding)
$afterRun = Get-SourceHashes
Write-Json (Join-Path $evidence 'source-after-run.json') $afterRun
$unchanged = $true
foreach ($key in $before.Keys) { if ($before[$key] -ne $afterRun[$key]) { $unchanged = $false } }
$inputUnchanged = (Get-FileHash -LiteralPath $test -Algorithm SHA256).Hash -eq $inputs.host -and (Get-FileHash -LiteralPath $observer -Algorithm SHA256).Hash -eq $inputs.observer
foreach ($variant in 1..5) { if ((Get-FileHash -LiteralPath (Join-Path $fixtures "production-$variant.dll") -Algorithm SHA256).Hash -ne $inputs["v$variant"]) { $inputUnchanged = $false } }
$passed = $completed -and $child.ExitCode -eq 0 -and $output -match 'test result: ok\. 1 passed; 0 failed;' -and $unchanged -and $inputUnchanged
Write-Json (Join-Path $evidence 'result.json') ([ordered]@{
    schema = 1; pid = $pidValue; birth_utc = $birth; exit_code = $child.ExitCode; timed_out = -not $completed
    passed = $passed; source_unchanged = $unchanged; input_unchanged = $inputUnchanged; sha256 = $inputs
    test_executable = $test; observer = $observer; polling = 'automatic three-second test-host loop; not production runner'; scope = 'Local production processing consumer, not game or observer capture reload.'
})
if (-not $passed) { throw "Production consumer fixture failed or provenance changed; evidence: $evidence" }
Write-Output "Production consumer fixture passed; evidence: $evidence"
