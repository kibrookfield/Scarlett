#Requires -Version 7.0
param(
    [Parameter(Mandatory)][string]$Runner,
    [Parameter(Mandatory)][ValidatePattern('^[A-Fa-f0-9]{64}$')][string]$RunnerSha256,
    [Parameter(Mandatory)][string]$Title,
    [Parameter(Mandatory)][ValidatePattern('^[A-Fa-f0-9]{64}$')][string]$TitleSha256,
    [Parameter(Mandatory)][string]$Observer,
    [Parameter(Mandatory)][ValidatePattern('^[A-Fa-f0-9]{64}$')][string]$ObserverSha256,
    [Parameter(Mandatory)][string]$Fixtures,
    [Parameter(Mandatory)][string]$RunDirectory,
    [ValidateRange(30, 60)][int]$TimeoutSeconds = 55
)
$ErrorActionPreference = 'Stop'
$Runner = (Resolve-Path -LiteralPath $Runner).ProviderPath
$Title = (Resolve-Path -LiteralPath $Title).ProviderPath
$Observer = (Resolve-Path -LiteralPath $Observer).ProviderPath
$Fixtures = (Resolve-Path -LiteralPath $Fixtures).ProviderPath
$RunDirectory = [IO.Path]::GetFullPath($RunDirectory)
if (Test-Path -LiteralPath $RunDirectory) { throw 'Run directory must be new.' }
foreach ($pair in @(@($Runner, $RunnerSha256), @($Title, $TitleSha256), @($Observer, $ObserverSha256))) {
    if ((Get-FileHash -LiteralPath $pair[0] -Algorithm SHA256).Hash -ine $pair[1]) { throw "Pin mismatch: $($pair[0])" }
}
New-Item -ItemType Directory -Path $RunDirectory | Out-Null
$titleDir = Join-Path $RunDirectory 'title'
$plugins = Join-Path $titleDir 'plugins'
New-Item -ItemType Directory -Path $plugins -Force | Out-Null
$localTitle = Join-Path $titleDir 'runner-title.exe'
Copy-Item -LiteralPath $Title -Destination $localTitle
$fixtureHashes = [ordered]@{}
foreach ($variant in 1..5) {
    $fixtureHashes["v$variant"] = (Get-FileHash -LiteralPath (Join-Path $Fixtures "production-$variant.dll") -Algorithm SHA256).Hash
}
$log = Join-Path $RunDirectory 'runner.log'
$stop = Join-Path $RunDirectory 'stop'
$out = Join-Path $RunDirectory 'stdout.txt'
$err = Join-Path $RunDirectory 'stderr.txt'
$config = Join-Path $RunDirectory 'victory.toml'
[IO.File]::WriteAllText($config, '[paths]')
$psi = [Diagnostics.ProcessStartInfo]::new()
$psi.FileName = $Runner
foreach ($arg in @('run', $localTitle, '--execute')) { $psi.ArgumentList.Add($arg) }
$psi.WorkingDirectory = $RunDirectory
$psi.UseShellExecute = $false; $psi.CreateNoWindow = $true
$psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true
foreach ($key in @($psi.Environment.Keys)) { if ($key.StartsWith('VICTORY_') -or $key.StartsWith('VIDISCRETE_')) { $psi.Environment.Remove($key) | Out-Null } }
$psi.Environment['VICTORY_CONFIG'] = $config
$psi.Environment['VICTORY_CACHE_DIR'] = Join-Path $RunDirectory 'cache'
$psi.Environment['VICTORY_DATA_DIR'] = Join-Path $RunDirectory 'data'
$psi.Environment['VICTORY_HOME'] = Join-Path $RunDirectory 'home'
$psi.Environment['VICTORY_LOG_FILE'] = $log
$psi.Environment['VICTORY_LOG'] = 'info'; $psi.Environment['RUST_LOG'] = 'info'; $psi.Environment['NO_COLOR'] = '1'
$psi.Environment['VICTORY_PLUGIN_RELOAD'] = '1'
$psi.Environment['VIDISCRETE_INTERCEPT_DLL'] = $Observer
$psi.Environment['VIDISCRETE_INTERCEPT_MODE'] = 'metadata'
$psi.Environment['VICTORY_RUNNER_FIXTURE_STOP'] = $stop
$clock = [Diagnostics.Stopwatch]::StartNew()
$child = $null; $stdoutStream = $null; $stderrStream = $null; $stdoutCopy = $null; $stderrCopy = $null
$result = [ordered]@{ passed = $false; failure = $null; runner_sha256 = $RunnerSha256; title_sha256 = $TitleSha256; observer_sha256 = $ObserverSha256; payload_sha256 = $fixtureHashes; phases = @(); scope = 'Synthetic title, real runner timer and production worker; no observer image replacement.' }
function Read-Shared([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return '' }
    $stream = [IO.File]::Open($Path, 'Open', 'Read', 'ReadWrite')
    try { $reader = [IO.StreamReader]::new($stream); try { return $reader.ReadToEnd() } finally { $reader.Dispose() } } finally { $stream.Dispose() }
}
function Check-Alive {
    if ($child.HasExited) { throw "Runner exited early: $($child.ExitCode)" }
    if ($clock.Elapsed.TotalSeconds -gt $TimeoutSeconds) { throw 'Runner deadline exceeded.' }
}
function Wait-Log([string]$Pattern, [int]$Start = 0) {
    while ($true) { Check-Alive; $text = Read-Shared $log; if ($text.Length -ge $Start -and $text.Substring($Start) -match $Pattern) { return }; Start-Sleep -Milliseconds 100 }
}
function Publish([int]$Variant) {
    $bytes = [IO.File]::ReadAllBytes((Join-Path $Fixtures "production-$Variant.dll"))
    $temp = Join-Path $plugins 'pending.tmp'; $active = Join-Path $plugins 'batch.reload.dll'
    [IO.File]::WriteAllBytes($temp, $bytes)
    if (Test-Path -LiteralPath $active) { [IO.File]::Replace($temp, $active, [NullString]::Value) } else { [IO.File]::Move($temp, $active) }
    if ((Get-FileHash -LiteralPath $active -Algorithm SHA256).Hash -ne $fixtureHashes["v$Variant"]) { throw 'Published fixture bytes differ from pin.' }
}
function ImagePattern([string]$Hex) {
    $bytes = for ($i = 0; $i -lt 64; $i += 2) { [Convert]::ToInt32($Hex.Substring($i, 2), 16) }
    return [regex]::Escape(($bytes -join ', '))
}
try {
    $child = [Diagnostics.Process]::Start($psi)
    $result.pid = $child.Id; $result.birth_utc = $child.StartTime.ToUniversalTime().ToString('o')
    $stdoutStream = [IO.FileStream]::new($out, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite, 1, $true)
    $stderrStream = [IO.FileStream]::new($err, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite, 1, $true)
    $stdoutCopy = $child.StandardOutput.BaseStream.CopyToAsync($stdoutStream); $stderrCopy = $child.StandardError.BaseStream.CopyToAsync($stderrStream)
    Wait-Log 'native metadata processing generation consumed[^\r\n]*generation=0'
    foreach ($variant in 1, 2) {
        Publish $variant
        $image = ImagePattern $fixtureHashes["v$variant"]
        Wait-Log "native metadata processing generation consumed[^\r\n]*image_id=\[$image\]"
        $result.phases += "v$variant consumed"
    }
    $offset = (Read-Shared $log).Length
    Publish 3
    Wait-Log 'API payload rejected; active generation retained[^\r\n]*batch\.reload\.dll[^\r\n]*unsupported' $offset
    $sampleCount = [regex]::Matches((Read-Shared $out), 'OBSERVER_SAMPLE pid=').Count
    Start-Sleep -Milliseconds 500
    if ([regex]::Matches((Read-Shared $out), 'OBSERVER_SAMPLE pid=').Count -le $sampleCount) { throw 'No observer progress after descriptor rejection.' }
    if ((Read-Shared $log).Substring($offset) -match 'native metadata processing generation consumed') { throw 'Rejected descriptor changed the consumed generation.' }
    $result.phases += 'invalid descriptor rejected'
    $offset = (Read-Shared $log).Length
    Publish 5
    $badImage = ImagePattern $fixtureHashes.v5
    Wait-Log "native metadata processing generation consumed[^\r\n]*image_id=\[$badImage\][^\r\n]*status=17" $offset
    Wait-Log 'native metadata processing failed; image quarantined' $offset
    $healthyImage = ImagePattern $fixtureHashes.v2
    Wait-Log "native metadata processing generation consumed[^\r\n]*image_id=\[$healthyImage\][^\r\n]*status=0" $offset
    $offset = (Read-Shared $log).Length
    Publish 5
    Start-Sleep -Milliseconds 3200
    Check-Alive
    if ((Read-Shared $log).Substring($offset) -match "native metadata processing generation consumed[^\r\n]*image_id=\[$badImage\]") { throw 'Quarantined image processed another batch.' }
    $result.phases += 'v5 failed; healthy v2 resumed; unchanged bad image quarantined'
    $offset = (Read-Shared $log).Length
    Publish 4
    Wait-Log 'native metadata processing generation consumed[^\r\n]*image_id=\[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0\]' $offset
    $result.phases += 'baseline restored'
    [IO.File]::WriteAllText($stop, 'stop')
    if (-not $child.WaitForExit(10000)) { throw 'Runner did not exit after stop.' }
    if ($child.ExitCode -ne 0) { throw "Runner exited $($child.ExitCode)." }
    if (-not $stdoutCopy.Wait(5000) -or -not $stderrCopy.Wait(5000)) { throw 'Capture did not finish.' }
    $stdoutStream.Flush(); $stderrStream.Flush()
    $samples = [regex]::Matches((Read-Shared $out), 'OBSERVER_SAMPLE pid=(\d+) seq=(\d+)')
    if ($samples.Count -lt 2) { throw 'Insufficient observer samples.' }
    foreach ($sample in $samples) { if ([int]$sample.Groups[1].Value -ne $child.Id) { throw 'Title PID changed.' } }
    if ([uint64]$samples[-1].Groups[2].Value -le [uint64]$samples[0].Groups[2].Value) { throw 'Title event production did not progress.' }
    if ((Get-FileHash -LiteralPath $Runner -Algorithm SHA256).Hash -ne $RunnerSha256 -or (Get-FileHash -LiteralPath $Observer -Algorithm SHA256).Hash -ne $ObserverSha256) { throw 'Pinned input changed.' }
    $result.exit_code = $child.ExitCode; $result.samples = $samples.Count
    $result.first_sample = $samples[0].Value; $result.last_sample = $samples[-1].Value; $result.passed = $true
} catch { $result.failure = $_.Exception.Message } finally {
    if ($child -and -not $child.HasExited) { $child.Kill(); if (-not $child.WaitForExit(5000)) { $result.failure += ' Cleanup failed.'; $result.passed = $false } }
    if ($stdoutCopy) { $null = $stdoutCopy.Wait(5000) }; if ($stderrCopy) { $null = $stderrCopy.Wait(5000) }
    if ($stdoutStream) { $stdoutStream.Dispose() }; if ($stderrStream) { $stderrStream.Dispose() }
    [IO.File]::WriteAllText((Join-Path $RunDirectory 'result.json'), (ConvertTo-Json -InputObject $result -Depth 8))
}
if (-not $result.passed) { throw "Runner fixture failed: $($result.failure); evidence: $RunDirectory" }
Write-Output "Actual runner observer fixture passed: $RunDirectory"
