#Requires -Version 5.1
param(
    [Parameter(Mandatory = $true)][string]$RunnerPath,
    [Parameter(Mandatory = $true)][string]$FixtureDirectory,
    [Parameter(Mandatory = $true)][string]$RunDirectory,
    [Parameter(Mandatory = $true)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$ExpectedRunnerSha256,
    [Parameter(Mandatory = $true)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$ExpectedFixtureManifestSha256,
    [ValidateRange(20, 40)][int]$TimeoutSec = 40,
    [ValidateRange(1, 2147483647)][int]$ProtectedPid = 17900,
    [switch]$ValidateOnly
)

$ErrorActionPreference = 'Stop'
$RunnerPath = [IO.Path]::GetFullPath($RunnerPath)
$FixtureDirectory = [IO.Path]::GetFullPath($FixtureDirectory)
$RunDirectory = [IO.Path]::GetFullPath($RunDirectory)
if (Test-Path -LiteralPath $RunDirectory) { throw 'RunDirectory must be a new isolated directory.' }
for ($ancestor = $RunDirectory; $ancestor; $ancestor = [IO.Path]::GetDirectoryName($ancestor)) {
    if (Test-Path -LiteralPath (Join-Path $ancestor '.victory-root')) {
        throw 'Runner cache/data and fixture execution must be outside source repositories.'
    }
}
if (-not (Test-Path -LiteralPath $RunnerPath -PathType Leaf)) { throw 'Runner executable does not exist.' }
$fixtureNames = @('runner-title.exe', 'runner-payload-1.dll', 'runner-payload-2.dll', 'runner-payload-3.dll')
foreach ($name in $fixtureNames) {
    if (-not (Test-Path -LiteralPath (Join-Path $FixtureDirectory $name) -PathType Leaf)) {
        throw "Missing fixture: $name"
    }
}
$sourceRunnerHash = (Get-FileHash -LiteralPath $RunnerPath -Algorithm SHA256).Hash
if ($sourceRunnerHash -ne $ExpectedRunnerSha256) { throw 'Runner differs from the expected reviewed artifact.' }
$fixtureManifestPath = Join-Path $FixtureDirectory 'fixture-manifest.json'
$fixtureManifestHash = (Get-FileHash -LiteralPath $fixtureManifestPath -Algorithm SHA256).Hash
if ($fixtureManifestHash -ne $ExpectedFixtureManifestSha256) { throw 'Fixture manifest differs from the expected reviewed artifact.' }
$fixtureManifest = Get-Content -LiteralPath $fixtureManifestPath -Raw | ConvertFrom-Json
$fixtureHashes = @{}
foreach ($file in $fixtureManifest.files) {
    $name = [string]$file.name
    if ($fixtureNames -notcontains $name -or $fixtureHashes.ContainsKey($name)) { throw "Unexpected or duplicate fixture: $name" }
    $item = Get-Item -LiteralPath (Join-Path $FixtureDirectory $name)
    $hash = (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash
    if ($item.Length -ne [long]$file.size -or $hash -ne [string]$file.sha256) { throw "Fixture identity mismatch: $name" }
    $fixtureHashes[$name] = $hash
}
if ($fixtureHashes.Count -ne $fixtureNames.Count) { throw 'Fixture manifest must bind all four inputs.' }
if ($ValidateOnly) {
    [ordered]@{ state = 'artifacts-verified-only'; native_executed = $false; runner_sha256 = $sourceRunnerHash;
        fixture_manifest_sha256 = $fixtureManifestHash; fixtures = $fixtureHashes } | ConvertTo-Json -Depth 4
    return
}

function Quote-Native([string]$Value) {
    $builder = New-Object Text.StringBuilder
    [void]$builder.Append('"')
    $slashes = 0
    foreach ($character in $Value.ToCharArray()) {
        if ($character -eq '\') { $slashes++; continue }
        if ($character -eq '"') { [void]$builder.Append(('\' * (2 * $slashes + 1))) }
        elseif ($slashes) { [void]$builder.Append(('\' * $slashes)) }
        $slashes = 0
        [void]$builder.Append($character)
    }
    [void]$builder.Append(('\' * (2 * $slashes)))
    [void]$builder.Append('"')
    $builder.ToString()
}

function Read-SharedText([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return '' }
    $stream = [IO.File]::Open($Path, 'Open', 'Read', 'ReadWrite')
    try { (New-Object IO.StreamReader($stream)).ReadToEnd() }
    finally { $stream.Dispose() }
}

function Process-Snapshot([int]$ProcessId) {
    if ($ProcessId -eq 0) { return $null }
    $process = Get-Process -Id $ProcessId -ErrorAction Stop
    try {
        [ordered]@{
            pid = $process.Id
            started_utc = $process.StartTime.ToUniversalTime().ToString('o')
            path = $process.Path
            sha256 = (Get-FileHash -LiteralPath $process.Path -Algorithm SHA256).Hash
        }
    } finally { $process.Dispose() }
}

New-Item -ItemType Directory -Path $RunDirectory | Out-Null
$runnerDirectory = Join-Path $RunDirectory 'runner'
$titleDirectory = Join-Path $RunDirectory 'title'
$payloadDirectory = Join-Path $RunDirectory 'payloads'
foreach ($directory in @($runnerDirectory, $titleDirectory, $payloadDirectory)) {
    New-Item -ItemType Directory -Path $directory | Out-Null
}
$runner = Join-Path $runnerDirectory 'victory.exe'
$title = Join-Path $titleDirectory 'runner-title.exe'
Copy-Item -LiteralPath $RunnerPath -Destination $runner
Copy-Item -LiteralPath (Join-Path $FixtureDirectory 'runner-title.exe') -Destination $title
foreach ($name in $fixtureNames | Select-Object -Skip 1) {
    Copy-Item -LiteralPath (Join-Path $FixtureDirectory $name) -Destination $payloadDirectory
}
if ((Get-FileHash -LiteralPath $runner -Algorithm SHA256).Hash -ne $ExpectedRunnerSha256) { throw 'Copied runner hash mismatch.' }
if ((Get-FileHash -LiteralPath $title -Algorithm SHA256).Hash -ne $fixtureHashes['runner-title.exe']) { throw 'Copied title hash mismatch.' }
foreach ($name in $fixtureNames | Select-Object -Skip 1) {
    if ((Get-FileHash -LiteralPath (Join-Path $payloadDirectory $name) -Algorithm SHA256).Hash -ne $fixtureHashes[$name]) { throw "Copied payload hash mismatch: $name" }
}
$config = Join-Path $RunDirectory 'victory.toml'
Set-Content -LiteralPath $config -Value '[paths]' -Encoding ascii
$stdoutPath = Join-Path $RunDirectory 'runner.out'
$stderrPath = Join-Path $RunDirectory 'runner.err'
$hostLog = Join-Path $RunDirectory 'runner-host.log'
$stopFile = Join-Path $RunDirectory 'fixture.stop'
$resultPath = Join-Path $RunDirectory 'result.json'
$expectedRunnerHash = (Get-FileHash -LiteralPath $runner -Algorithm SHA256).Hash
$result = [ordered]@{
    schema = 1
    purpose = 'Actual runner automatic HLE payload adoption; no manual poll'
    started_utc = [DateTime]::UtcNow.ToString('o')
    completed_utc = $null
    passed = $false
    failure = $null
    scope = 'Synthetic title only; not observer reload or game compatibility'
    protected_before = $null
    protected_after = $null
    runner = $runner
    runner_sha256 = $expectedRunnerHash
    fixture_manifest_sha256 = $fixtureManifestHash
    runner_pid = $null
    runner_started_utc = $null
    runner_exit = $null
    runner_stopped_by_harness = $false
    deadline_seconds = $TimeoutSec
    elapsed_ms = $null
    title_sha256 = (Get-FileHash -LiteralPath $title -Algorithm SHA256).Hash
    payloads = @()
    phases = @()
    publications = @()
    stdout = $stdoutPath
    stderr = $stderrPath
    host_log = $hostLog
    cleanup_error = $null
}
$child = $null
$stdoutStream = $null
$stderrStream = $null
$stdoutCopy = $null
$stderrCopy = $null
$clock = [Diagnostics.Stopwatch]::StartNew()
$phases = New-Object 'Collections.Generic.List[object]'

function Child-Info([string[]]$Arguments, [string]$LogFile) {
    $info = New-Object Diagnostics.ProcessStartInfo
    $info.FileName = $runner
    $info.Arguments = ($Arguments | ForEach-Object { Quote-Native $_ }) -join ' '
    $info.WorkingDirectory = $RunDirectory
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    foreach ($key in @($info.EnvironmentVariables.Keys)) {
        if ($key.StartsWith('VICTORY_', [StringComparison]::OrdinalIgnoreCase) -or
            $key.StartsWith('VIDISCRETE_', [StringComparison]::OrdinalIgnoreCase)) {
            $info.EnvironmentVariables.Remove($key)
        }
    }
    $info.EnvironmentVariables['VICTORY_CONFIG'] = $config
    $info.EnvironmentVariables['VICTORY_CACHE_DIR'] = Join-Path $RunDirectory 'cache'
    $info.EnvironmentVariables['VICTORY_DATA_DIR'] = Join-Path $RunDirectory 'data'
    $info.EnvironmentVariables['VICTORY_HOME'] = Join-Path $RunDirectory 'home'
    $info.EnvironmentVariables['VICTORY_LOG_FILE'] = $LogFile
    $info.EnvironmentVariables['VICTORY_LOG'] = 'info'
    $info.EnvironmentVariables['RUST_LOG'] = 'info'
    $info.EnvironmentVariables['NO_COLOR'] = '1'
    $info.EnvironmentVariables['VICTORY_PLUGIN_RELOAD'] = '1'
    $info.EnvironmentVariables['VICTORY_RUNNER_FIXTURE_STOP'] = $stopFile
    $info
}

function Inspect-Hash([string]$Path, [int]$Variant) {
    $inspection = New-Object Diagnostics.Process
    $inspection.StartInfo = Child-Info @('inspect', $Path) (Join-Path $RunDirectory "inspect-$Variant.log")
    $started = $false
    try {
        $started = $inspection.Start()
        if (-not $started) { throw 'Could not start source hash inspection.' }
        $outputTask = $inspection.StandardOutput.ReadToEndAsync()
        $errorTask = $inspection.StandardError.ReadToEndAsync()
        $remaining = [int][Math]::Max(1, [Math]::Min(8000, ($TimeoutSec * 1000) - $clock.ElapsedMilliseconds))
        if (-not $inspection.WaitForExit($remaining)) {
            $inspection.Kill()
            if (-not $inspection.WaitForExit(5000)) { throw 'Source hash inspection termination was not confirmed.' }
            throw 'Source hash inspection timed out.'
        }
        $output = $outputTask.GetAwaiter().GetResult()
        $errors = $errorTask.GetAwaiter().GetResult()
        Set-Content -LiteralPath (Join-Path $RunDirectory "inspect-$Variant.out") -Value $output -Encoding ascii
        Set-Content -LiteralPath (Join-Path $RunDirectory "inspect-$Variant.err") -Value $errors -Encoding ascii
        if ($inspection.ExitCode -ne 0) { throw "Source inspection exited $($inspection.ExitCode)." }
        $match = [regex]::Match($output, '(?m)^blake3\s+([0-9a-f]{64})\s*$')
        if (-not $match.Success) { throw 'Source inspection did not report BLAKE3.' }
        $match.Groups[1].Value
    } finally {
        if ($started -and -not $inspection.HasExited) {
            $inspection.Kill()
            if (-not $inspection.WaitForExit(5000)) { throw 'Source hash inspection cleanup did not terminate its owned child.' }
        }
        $inspection.Dispose()
    }
}

function Assert-Child {
    if ($clock.Elapsed.TotalSeconds -ge $TimeoutSec) { throw 'Automatic runner test deadline exceeded.' }
    if ($child.HasExited) { throw "Runner exited before all phases: $($child.ExitCode)." }
    if ($child.Id -ne $result.runner_pid -or
        $child.StartTime.ToUniversalTime().ToString('o') -ne $result.runner_started_utc) {
        throw 'Runner process identity changed.'
    }
}

function Samples {
    $text = Read-SharedText $stdoutPath
    @([regex]::Matches($text, '(?m)^RELOAD_SAMPLE pid=(\d+) seq=(\d+) tick=(\d+) imported=(\d+) cached=(\d+) gate=(\d+)\r?\n') | ForEach-Object {
        [pscustomobject]@{ pid = [int]$_.Groups[1].Value; seq = [int]$_.Groups[2].Value;
            tick = [uint64]$_.Groups[3].Value; imported = [int]$_.Groups[4].Value;
            cached = [int]$_.Groups[5].Value; gate = $_.Groups[6].Value }
    })
}

function Publications {
    $text = Read-SharedText $hostLog
    @([regex]::Matches($text, '(?m)^.*API payload generation published[^\r\n]*hash=([0-9a-f]{64})[^\r\n]*generation=(\d+)[^\r\n]*\r?$') | ForEach-Object {
        [pscustomobject]@{ hash = $_.Groups[1].Value; generation = [int]$_.Groups[2].Value; line = $_.Value.Trim() }
    })
}

function Wait-Value([string]$Phase, [int]$Value, [int]$AfterSequence, [int]$Generation, [string]$Blake3) {
    while ($true) {
        Assert-Child
        $matching = @(Samples | Where-Object { $_.seq -gt $AfterSequence -and $_.imported -eq $Value -and $_.cached -eq $Value })
        $published = @(Publications)
        $adopted = $Generation -eq 0 -or @($published | Where-Object { $_.generation -eq $Generation -and $_.hash -eq $Blake3 }).Count -eq 1
        if ($matching.Count -ge 2 -and $adopted) {
            if ((Get-FileHash -LiteralPath $runner -Algorithm SHA256).Hash -ne $expectedRunnerHash) {
                throw 'Runner executable bytes changed during the test.'
            }
            $last = $matching[-1]
            [void]$phases.Add([ordered]@{ name = $Phase; elapsed_ms = $clock.ElapsedMilliseconds;
                sample = $last; generation = $Generation; blake3 = $Blake3 })
            return $last.seq
        }
        Start-Sleep -Milliseconds 100
    }
}

function Publish-Bytes([byte[]]$Bytes) {
    Assert-Child
    $plugins = Join-Path $titleDirectory 'plugins'
    if (-not (Test-Path -LiteralPath $plugins)) { New-Item -ItemType Directory -Path $plugins | Out-Null }
    $temporary = Join-Path $plugins ([guid]::NewGuid().ToString('N') + '.image')
    $active = Join-Path $plugins 'runner.reload.dll'
    [IO.File]::WriteAllBytes($temporary, $Bytes)
    if (Test-Path -LiteralPath $active) { [IO.File]::Replace($temporary, $active, [NullString]::Value) }
    else { [IO.File]::Move($temporary, $active) }
}

try {
    $result.protected_before = Process-Snapshot $ProtectedPid
    $payloadInfo = @()
    foreach ($variant in 1..3) {
        $path = Join-Path $payloadDirectory "runner-payload-$variant.dll"
        $payloadInfo += [ordered]@{ variant = $variant; path = $path;
            sha256 = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash;
            blake3 = Inspect-Hash $path $variant }
    }
    $result.payloads = $payloadInfo
    if (Test-Path -LiteralPath (Join-Path $titleDirectory 'plugins')) { throw 'Initial plugin folder unexpectedly exists.' }
    if ($clock.Elapsed.TotalSeconds -ge $TimeoutSec) { throw 'Deadline exceeded during preflight.' }
    $child = New-Object Diagnostics.Process
    $child.StartInfo = Child-Info @('run', $title, '--execute') $hostLog
    if (-not $child.Start()) { throw 'Could not start the isolated runner.' }
    $result.runner_pid = $child.Id
    $result.runner_started_utc = $child.StartTime.ToUniversalTime().ToString('o')
    if ($child.Id -eq $ProtectedPid) { throw 'Runner PID unexpectedly matches protected process.' }
    $stdoutStream = [IO.FileStream]::new($stdoutPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite, 1, $true)
    $stderrStream = [IO.FileStream]::new($stderrPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite, 1, $true)
    $stdoutCopy = $child.StandardOutput.BaseStream.CopyToAsync($stdoutStream)
    $stderrCopy = $child.StandardError.BaseStream.CopyToAsync($stderrStream)
    $sequence = Wait-Value 'baseline-before-folder' 0 0 0 ''
    Publish-Bytes ([IO.File]::ReadAllBytes($payloadInfo[0].path))
    $sequence = Wait-Value 'version-1' 101 $sequence 1 $payloadInfo[0].blake3
    Publish-Bytes ([IO.File]::ReadAllBytes($payloadInfo[1].path))
    $sequence = Wait-Value 'version-2' 202 $sequence 2 $payloadInfo[1].blake3

    $invalidStartSequence = (@(Samples)[-1]).seq
    $partial = [IO.File]::ReadAllBytes($payloadInfo[1].path)[0..127]
    Publish-Bytes ([byte[]]$partial)
    while ((Read-SharedText $hostLog) -notmatch 'API payload rejected; active generation retained[^\r\n]*runner\.reload\.dll') {
        Assert-Child
        Start-Sleep -Milliseconds 100
    }
    $retentionUntil = $clock.ElapsedMilliseconds + 3200
    while ($clock.ElapsedMilliseconds -lt $retentionUntil) {
        Assert-Child
        if (@(Publications).Count -ne 2) { throw 'Partial candidate changed the publication count.' }
        Start-Sleep -Milliseconds 100
    }
    $invalidEndSequence = (@(Samples)[-1]).seq
    $invalidSamples = @(Samples | Where-Object { $_.seq -gt $invalidStartSequence -and $_.seq -le $invalidEndSequence })
    if ($invalidSamples.Count -lt 2 -or @($invalidSamples | Where-Object { $_.imported -ne 202 -or $_.cached -ne 202 }).Count -ne 0) {
        throw 'Invalid-candidate interval lacked fresh retained samples or changed imported/cached behavior.'
    }
    [void]$phases.Add([ordered]@{ name = 'partial-candidate-retained'; elapsed_ms = $clock.ElapsedMilliseconds;
        start_sequence = $invalidStartSequence; end_sequence = $invalidEndSequence;
        fresh_samples = $invalidSamples.Count; sample = $invalidSamples[-1]; generation = 2; blake3 = $payloadInfo[1].blake3 })
    $sequence = $invalidEndSequence
    Publish-Bytes ([IO.File]::ReadAllBytes($payloadInfo[2].path))
    $sequence = Wait-Value 'baseline-restored' 0 $sequence 3 $payloadInfo[2].blake3
    [IO.File]::WriteAllText($stopFile, 'stop')
    $remaining = [int][Math]::Max(1, ($TimeoutSec * 1000) - $clock.ElapsedMilliseconds)
    if (-not $child.WaitForExit($remaining)) { throw 'Runner did not stop by its test deadline.' }
    $result.runner_exit = $child.ExitCode
    if (-not $stdoutCopy.Wait(5000) -or -not $stderrCopy.Wait(5000)) { throw 'Output capture did not complete.' }
    $stdoutStream.Flush()
    $stderrStream.Flush()
    $output = Read-SharedText $stdoutPath
    if ($child.ExitCode -ne 0 -or $output -notmatch 'RELOAD_DONE reason=stop' -or $output -notmatch 'title exited with 0') {
        throw 'Runner/fixture did not complete with the expected zero exit.'
    }
    $allSamples = @(Samples)
    if (@($allSamples | Where-Object { $_.pid -ne $result.runner_pid }).Count -ne 0) { throw 'Title observed another process identity.' }
    if (@($allSamples | Select-Object -ExpandProperty gate -Unique).Count -ne 1 -or $allSamples[0].gate -eq '0') {
        throw 'Cached gate address changed or was null.'
    }
    $result.publications = @(Publications)
    if ($result.publications.Count -ne 3) { throw 'Unexpected final generation count.' }
    if ((Get-FileHash -LiteralPath $runner -Algorithm SHA256).Hash -ne $expectedRunnerHash) { throw 'Runner hash changed.' }
    $result.protected_after = Process-Snapshot $ProtectedPid
    if (($result.protected_before | ConvertTo-Json -Compress) -ne ($result.protected_after | ConvertTo-Json -Compress)) {
        throw 'Protected process identity changed during the fixture.'
    }
    $result.passed = $true
} catch {
    $result.failure = $_.Exception.Message
} finally {
    if ($child) {
        try {
            if (-not $child.HasExited) {
                $child.Kill()
                $result.runner_stopped_by_harness = $true
                if (-not $child.WaitForExit(5000)) { throw 'Owned runner termination was not confirmed.' }
            }
            if ($child.HasExited) { $result.runner_exit = $child.ExitCode }
            foreach ($copy in @($stdoutCopy, $stderrCopy)) {
                if ($copy -and -not $copy.Wait(5000)) { throw 'Capture task remained active during cleanup.' }
            }
        } catch {
            $result.passed = $false
            $result.cleanup_error = $_.Exception.Message
            $result.failure = "$($result.failure) Cleanup failed: $($_.Exception.Message)"
        }
        $child.Dispose()
    }
    if ($stdoutStream) { $stdoutStream.Dispose() }
    if ($stderrStream) { $stderrStream.Dispose() }
    if ($result.protected_before -and -not $result.protected_after) {
        try {
            $result.protected_after = Process-Snapshot $ProtectedPid
            if (($result.protected_before | ConvertTo-Json -Compress) -ne ($result.protected_after | ConvertTo-Json -Compress)) {
                $result.passed = $false
                $result.failure = "$($result.failure) Protected process identity changed."
            }
        } catch {
            $result.passed = $false
            $result.cleanup_error = "$($result.cleanup_error) Protected process recheck failed: $($_.Exception.Message)"
        }
    }
    $result.phases = @($phases.ToArray())
    if ($result.cleanup_error) {
        $result.passed = $false
        if (-not $result.failure) { $result.failure = "Cleanup failed: $($result.cleanup_error)" }
    }
    $result.elapsed_ms = $clock.ElapsedMilliseconds
    $result.completed_utc = [DateTime]::UtcNow.ToString('o')
    $result | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $resultPath -Encoding ascii
    Write-Output "Runner fixture result: $resultPath"
}
if (-not $result.passed) { throw $result.failure }
