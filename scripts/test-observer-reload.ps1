#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$TestExecutable,
    [Parameter(Mandatory)][string]$FixtureDirectory,
    [Parameter(Mandatory)][string]$ObserverDll,
    [Parameter(Mandatory)][ValidatePattern('^[A-Fa-f0-9]{64}$')][string]$ExpectedObserverSha256,
    [Parameter(Mandatory)][string]$EvidenceDirectory,
    [ValidateRange(5, 120)][int]$TimeoutSeconds = 45
)

$ErrorActionPreference = 'Stop'
$test = (Resolve-Path -LiteralPath $TestExecutable).ProviderPath
$fixtures = (Resolve-Path -LiteralPath $FixtureDirectory).ProviderPath
$observer = (Resolve-Path -LiteralPath $ObserverDll).ProviderPath
$evidence = [IO.Path]::GetFullPath($EvidenceDirectory)
if (Test-Path -LiteralPath $evidence) { throw 'Evidence directory must be new.' }
$inputs = @($test, $observer) + @(1..4 | ForEach-Object { Join-Path $fixtures "payload-$_.dll" })
$hashes = [ordered]@{}
foreach ($path in $inputs) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing input: $path" }
    $hashes[$path] = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
}
if ($hashes[$observer] -ine $ExpectedObserverSha256) { throw 'Observer does not match the explicitly pinned artifact.' }
$null = New-Item -ItemType Directory -Path $evidence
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
$psi.Environment['OBSERVER_RELOAD_FIXTURES'] = $fixtures
$psi.Environment.Remove('VICTORY_PLUGIN_RELOAD') | Out-Null
$started = [DateTime]::UtcNow
$child = $null
$completed = $false
try {
    $child = [Diagnostics.Process]::Start($psi)
    $pidValue = $child.Id
    $birth = $child.StartTime.ToUniversalTime().ToString('o')
    $stdout = $child.StandardOutput.ReadToEndAsync()
    $stderr = $child.StandardError.ReadToEndAsync()
    $completed = $child.WaitForExit($TimeoutSeconds * 1000)
    if (-not $completed) {
        $child.Kill()
        if (-not $child.WaitForExit(5000)) { throw 'Owned fixture termination was not confirmed.' }
    }
    $output = $stdout.GetAwaiter().GetResult()
    $errorText = $stderr.GetAwaiter().GetResult()
} finally {
    if ($child -and -not $child.HasExited) {
        $child.Kill()
        if (-not $child.WaitForExit(5000)) { throw 'Owned fixture cleanup was not confirmed.' }
    }
}
$encoding = [Text.UTF8Encoding]::new($false)
[IO.File]::WriteAllText((Join-Path $evidence 'stdout.txt'), $output, $encoding)
[IO.File]::WriteAllText((Join-Path $evidence 'stderr.txt'), $errorText, $encoding)
$success = $completed -and $child.ExitCode -eq 0 -and $output -match 'test result: ok\. 1 passed; 0 failed;'
$result = [ordered]@{
    schema = 1; scope = 'Disposable local processing fixture; not observer capture reload or game test.'
    started_utc = $started.ToString('o'); finished_utc = [DateTime]::UtcNow.ToString('o')
    pid = $pidValue; birth_utc = $birth; timeout_seconds = $TimeoutSeconds
    timed_out = -not $completed; exit_code = $child.ExitCode; passed = $success
    input_sha256 = $hashes; wrapper_sha256 = (Get-FileHash -LiteralPath $PSCommandPath -Algorithm SHA256).Hash
    stdout_sha256 = (Get-FileHash -LiteralPath (Join-Path $evidence 'stdout.txt') -Algorithm SHA256).Hash
    stderr_sha256 = (Get-FileHash -LiteralPath (Join-Path $evidence 'stderr.txt') -Algorithm SHA256).Hash
    limitation = 'Observer ingress stays resident; fixture polling mode is stated in stdout. No game or bed.'
}
[IO.File]::WriteAllText((Join-Path $evidence 'result.json'), (ConvertTo-Json -InputObject $result -Depth 8), $encoding)
if (-not $success) { throw "Disposable observer fixture failed or timed out; evidence: $evidence" }
Write-Output "Observer processing fixture passed; evidence: $evidence"
