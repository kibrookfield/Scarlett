#Requires -Version 7.0
param(
    [Parameter(Mandatory)][string]$TestExecutable,
    [Parameter(Mandatory)][string]$FixtureDirectory,
    [Parameter(Mandatory)][string]$ObserverDll,
    [Parameter(Mandatory)][ValidatePattern('^[A-Fa-f0-9]{64}$')][string]$ExpectedHostSha256,
    [Parameter(Mandatory)][ValidatePattern('^[A-Fa-f0-9]{64}$')][string]$ExpectedObserverSha256,
    [Parameter(Mandatory)][string]$EvidenceDirectory
)
$ErrorActionPreference = 'Stop'
$test = (Resolve-Path -LiteralPath $TestExecutable).ProviderPath
$observer = (Resolve-Path -LiteralPath $ObserverDll).ProviderPath
$fixtures = (Resolve-Path -LiteralPath $FixtureDirectory).ProviderPath
$out = [IO.Path]::GetFullPath($EvidenceDirectory)
if (Test-Path -LiteralPath $out) { throw 'Evidence directory must be new.' }
$inputs = @($test, $observer) + @(1..4 | ForEach-Object { Join-Path $fixtures "payload-$_.dll" })
$hashes = [ordered]@{}
foreach ($path in $inputs) { $hashes[$path] = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash }
if ($hashes[$test] -ine $ExpectedHostSha256 -or $hashes[$observer] -ine $ExpectedObserverSha256) { throw 'Pinned input hash mismatch.' }
$null = New-Item -ItemType Directory -Path $out
$watch = Join-Path $out 'watch'
$null = New-Item -ItemType Directory -Path $watch
$psi = [Diagnostics.ProcessStartInfo]::new()
$psi.FileName = $test
$psi.ArgumentList.Add('--ignored')
$psi.ArgumentList.Add('--test-threads=1'); $psi.ArgumentList.Add('--nocapture')
$psi.UseShellExecute = $false; $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true; $psi.CreateNoWindow = $true
$psi.Environment['VIDISCRETE_INTERCEPT_DLL'] = $observer
$psi.Environment['OBSERVER_RELOAD_WATCH_DIR'] = $watch
$psi.Environment.Remove('VICTORY_PLUGIN_RELOAD') | Out-Null
$child = $null; $lines = [Collections.Generic.List[string]]::new(); $phases = [Collections.Generic.List[object]]::new()
$clock = [Diagnostics.Stopwatch]::StartNew(); $passed = $false; $failure = $null; $gate = $null; $lastSeq = 0; $rejection = $null
function Next-Line {
    if ($clock.Elapsed.TotalSeconds -ge 40) { throw 'Fixture deadline exceeded.' }
    $task = $child.StandardOutput.ReadLineAsync()
    if (-not $task.Wait(3000)) { throw 'Fixture output stalled.' }
    $line = $task.Result
    if ($null -eq $line) { throw 'Fixture exited before completing phases.' }
    $lines.Add($line)
    if ($line -match '^REJECTION pid=(\d+) count=1 reason=unsupported-descriptor path=batch\.reload\.dll$') {
        if ([int]$Matches[1] -ne $child.Id) { throw 'Rejection belongs to a different process.' }
        $script:rejection = $line
    }
    return $line
}
function Next-Sample {
    while ($true) {
        $line = Next-Line
        $m = [regex]::Match($line, 'SAMPLE pid=(\d+) seq=(\d+) value=(\d+) gate=(\d+)')
        if (-not $m.Success) { continue }
        $sample = @{ pid=[int]$m.Groups[1].Value; seq=[long]$m.Groups[2].Value; value=[long]$m.Groups[3].Value; gate=$m.Groups[4].Value }
        if ($sample.pid -ne $child.Id -or $sample.seq -le $script:lastSeq) { throw 'Host identity or sequence changed.' }
        if ($null -eq $script:gate) { $script:gate = $sample.gate }
        if ($sample.gate -cne $script:gate) { throw 'Cached gate address changed.' }
        $script:lastSeq = $sample.seq
        return $sample
    }
}
function Publish([int]$Variant) {
    $destination = Join-Path $watch 'batch.reload.dll'
    $staged = Join-Path $watch 'batch.pending'
    [IO.File]::Copy((Join-Path $fixtures "payload-$Variant.dll"), $staged)
    if ([IO.File]::Exists($destination)) { [IO.File]::Replace($staged, $destination, [NullString]::Value) }
    else { [IO.File]::Move($staged, $destination) }
}
function Await-Value([long]$Offset) {
    while ($true) {
        $s = Next-Sample
        if ($s.value -eq (4294967511 + 6 * $s.seq + $Offset)) { return $s }
    }
}
try {
    $child = [Diagnostics.Process]::Start($psi)
    $birth = $child.StartTime.ToUniversalTime().ToString('o')
    $stderrTask = $child.StandardError.ReadToEndAsync()
    $phases.Add(@{name='baseline';sample=(Await-Value 0)})
    Publish 1; $phases.Add(@{name='v1';sample=(Await-Value 100000)})
    Publish 2; $phases.Add(@{name='v2';sample=(Await-Value 200000)})
    Publish 3
    $retained = [Collections.Generic.List[object]]::new()
    for ($i=0; $i -lt 20; $i++) {
        $s = Next-Sample
        if ($s.value -ne (4294967511 + 6 * $s.seq + 200000)) { throw 'Invalid candidate did not retain v2.' }
        $retained.Add($s)
    }
    if (-not $rejection) { throw 'Invalid descriptor rejection was not observed.' }
    $phases.Add(@{name='invalid-retained';rejection=$rejection;candidate_sha256=$hashes[(Join-Path $fixtures 'payload-3.dll')];samples=@($retained.ToArray())})
    Publish 4; $phases.Add(@{name='baseline-restored';sample=(Await-Value 0)})
    [IO.File]::WriteAllText((Join-Path $watch 'STOP'), 'stop')
    while ($true) { if ((Next-Line) -match 'STOPPED pid=') { break } }
    if (-not $child.WaitForExit(3000) -or $child.ExitCode -ne 0) { throw 'Fixture did not exit successfully.' }
    $passed = $true
} catch { $failure = $_.Exception.Message }
finally {
    if ($child -and -not $child.HasExited) { $child.Kill(); $child.WaitForExit() }
    $stderr = if ($stderrTask) { $stderrTask.GetAwaiter().GetResult() } else { '' }
    $encoding = [Text.UTF8Encoding]::new($false)
    [IO.File]::WriteAllLines((Join-Path $out 'stdout.txt'), $lines.ToArray(), $encoding)
    [IO.File]::WriteAllText((Join-Path $out 'stderr.txt'), $stderr, $encoding)
    $result = [ordered]@{schema=1; scope='Disposable timed host, real observer ingress, reloadable processing only';
        passed=$passed; failure=$failure; pid=$(if($child){$child.Id}else{$null}); birth_utc=$birth;
        exit_code=$(if($child){$child.ExitCode}else{$null}); elapsed_ms=$clock.ElapsedMilliseconds;
        input_sha256=$hashes; phases=@($phases.ToArray()); gate=$gate;
        wrapper_sha256=(Get-FileHash -LiteralPath $PSCommandPath -Algorithm SHA256).Hash;
        limitation='Host timer calls poll; not the production runner or observer capture replacement.'}
    [IO.File]::WriteAllText((Join-Path $out 'result.json'), (ConvertTo-Json -InputObject $result -Depth 10), $encoding)
}
if (-not $passed) { throw "Automatic fixture failed: $failure; evidence: $out" }
Write-Output "Timed host processing fixture passed; evidence: $out"
