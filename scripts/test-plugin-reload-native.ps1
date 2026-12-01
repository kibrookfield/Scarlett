#Requires -Version 5.1
param(
    [Parameter(Mandatory = $true)][string]$ArtifactRoot,
    [ValidateRange(1, 2147483647)][int]$ProtectedPid = 17900,
    [ValidateRange(1, 30)][int]$TimeoutSeconds = 30,
    [switch]$ValidateOnly
)

$ErrorActionPreference = 'Stop'
$ArtifactRoot = (Resolve-Path -LiteralPath $ArtifactRoot).ProviderPath
$manifestPath = Join-Path $ArtifactRoot 'manifest.json'
$manifestHash = (Get-FileHash -LiteralPath $manifestPath -Algorithm SHA256).Hash
if ($manifestHash -ne 'C4173722F2801AB4C2FE38BD2C31E7D4CBDCAB969EEBB187FF3FCDD65EFE4EC5') {
    throw 'Native fixture manifest differs from the reviewed 13-artifact package.'
}
$manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
$required = @('plugin_reload.exe', 'plugin_reload_resolution.exe', 'fixtures\reload_title.dll', 'fixtures\reload-helper.dll')
$required += @(1..9 | ForEach-Object { "fixtures\payload-$_.dll" })
$seen = @{}
$verified = @(foreach ($file in $manifest.files) {
    $relative = [string]$file.path
    $full = [IO.Path]::GetFullPath((Join-Path $ArtifactRoot $relative))
    if (-not $full.StartsWith($ArtifactRoot.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
        throw "Artifact escapes package: $relative"
    }
    if ($seen.ContainsKey($relative)) { throw "Duplicate artifact: $relative" }
    if ($required -notcontains $relative) { throw "Unexpected artifact: $relative" }
    $item = Get-Item -LiteralPath $full
    $hash = (Get-FileHash -LiteralPath $full -Algorithm SHA256).Hash
    if ($item.Length -ne [long]$file.size -or $hash -ne [string]$file.sha256) {
        throw "Artifact hash or size mismatch: $relative"
    }
    $seen[$relative] = $hash
    [ordered]@{ path = $relative; size = $item.Length; sha256 = $hash }
})
if ($verified.Count -ne $required.Count) { throw 'The package must contain all 13 manifested binaries.' }
if ($ValidateOnly) {
    [ordered]@{ state = 'artifacts-verified-only'; files = $verified; native_executed = $false } | ConvertTo-Json -Depth 5
    return
}

$runRoot = Join-Path $ArtifactRoot ('_results\' + [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssfffZ') + '-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $runRoot | Out-Null
$resultPath = Join-Path $runRoot 'result.json'
$result = [ordered]@{
    schema = 1; started_utc = [DateTime]::UtcNow.ToString('o'); completed_utc = $null
    state = 'preflight'; passed = $false; artifact_root = $ArtifactRoot
    manifest_sha256 = $manifestHash
    wrapper_sha256 = (Get-FileHash -LiteralPath $PSCommandPath -Algorithm SHA256).Hash
    files = $verified; protected_before = $null; protected_after = $null
    protected_unchanged = $false; tests = @(); failure = $null
}
$ownedChild = $null
$exitCode = 1

function Save-Result {
    $result | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $resultPath -Encoding ascii
}

function Read-ProtectedIdentity {
    $process = Get-Process -Id $ProtectedPid -ErrorAction Stop
    try {
        [ordered]@{
            pid = $process.Id
            start_utc = $process.StartTime.ToUniversalTime().ToString('o')
            path = $process.Path
            sha256 = (Get-FileHash -LiteralPath $process.Path -Algorithm SHA256).Hash
        }
    } finally { $process.Dispose() }
}

function Stop-OwnedChild {
    if ($null -eq $ownedChild -or $ownedChild.HasExited) { return }
    if ($ownedChild.Id -eq $ProtectedPid) { throw 'Refusing to stop the protected process.' }
    $ownedChild.Kill()
    if (-not $ownedChild.WaitForExit(5000)) { throw 'Owned test process did not exit after timeout cleanup.' }
}

try {
    $result.protected_before = Read-ProtectedIdentity
    Save-Result
    foreach ($name in @('plugin_reload.exe', 'plugin_reload_resolution.exe')) {
        $record = [ordered]@{
            name = $name; pid = $null; start_utc = $null; completed_utc = $null
            sha256 = $seen[$name]; timeout_seconds = $TimeoutSeconds
            exit_code = $null; timed_out = $false; passed = $false; failure = $null
            stdout = (Join-Path $runRoot ($name + '.out'))
            stderr = (Join-Path $runRoot ($name + '.err'))
        }
        $result.tests += $record
        $result.state = 'running-' + $name
        Save-Result
        $info = New-Object Diagnostics.ProcessStartInfo
        $info.FileName = Join-Path $ArtifactRoot $name
        $info.WorkingDirectory = $ArtifactRoot
        $info.Arguments = '--test-threads=1 --nocapture'
        if ($name -eq 'plugin_reload.exe') { $info.Arguments += ' --ignored' }
        $info.UseShellExecute = $false
        $info.CreateNoWindow = $true
        $info.RedirectStandardOutput = $true
        $info.RedirectStandardError = $true
        foreach ($key in @($info.EnvironmentVariables.Keys)) {
            if ($key -match '^(VICTORY_|VIDISCRETE_)') { $info.EnvironmentVariables.Remove($key) }
        }
        $info.EnvironmentVariables['VICTORY_RELOAD_FIXTURES'] = Join-Path $ArtifactRoot 'fixtures'
        $info.EnvironmentVariables['RUST_BACKTRACE'] = '1'
        $ownedChild = New-Object Diagnostics.Process
        $ownedChild.StartInfo = $info
        if (-not $ownedChild.Start()) { throw "Could not start $name" }
        $record.pid = $ownedChild.Id
        $record.start_utc = $ownedChild.StartTime.ToUniversalTime().ToString('o')
        $stdoutTask = $ownedChild.StandardOutput.ReadToEndAsync()
        $stderrTask = $ownedChild.StandardError.ReadToEndAsync()
        Save-Result
        if (-not $ownedChild.WaitForExit($TimeoutSeconds * 1000)) {
            $record.timed_out = $true
            Stop-OwnedChild
        }
        if (-not $stdoutTask.Wait(5000) -or -not $stderrTask.Wait(5000)) {
            throw "Output capture did not finish for $name"
        }
        $stdoutText = $stdoutTask.Result
        $stderrText = $stderrTask.Result
        [IO.File]::WriteAllText($record.stdout, $stdoutText)
        [IO.File]::WriteAllText($record.stderr, $stderrText)
        $record.exit_code = $ownedChild.ExitCode
        $record.completed_utc = [DateTime]::UtcNow.ToString('o')
        $record.passed = -not $record.timed_out -and $record.exit_code -eq 0 -and $stdoutText -match 'test result:\s+ok\.\s+1 passed;\s+0 failed;'
        $ownedChild.Dispose()
        $ownedChild = $null
        Save-Result
        if (-not $record.passed) {
            if ($record.timed_out) { $exitCode = 124 }
            throw "Native test did not pass: $name (exit $($record.exit_code), timeout $($record.timed_out))"
        }
    }
    $result.state = 'tests-passed'
    $exitCode = 0
} catch {
    $result.failure = $_.Exception.Message
    $result.state = 'failed'
} finally {
    try { Stop-OwnedChild } catch { $result.failure = "$($result.failure); cleanup: $($_.Exception.Message)"; $exitCode = 1 }
    if ($null -ne $ownedChild) { $ownedChild.Dispose() }
    if ($null -ne $result.protected_before) {
        try {
            $result.protected_after = Read-ProtectedIdentity
            $result.protected_unchanged = $result.protected_before.pid -eq $result.protected_after.pid -and
                $result.protected_before.start_utc -eq $result.protected_after.start_utc -and
                $result.protected_before.path -eq $result.protected_after.path -and
                $result.protected_before.sha256 -eq $result.protected_after.sha256
        } catch { $result.failure = "$($result.failure); protected identity: $($_.Exception.Message)" }
    }
    $result.passed = $exitCode -eq 0 -and $result.protected_unchanged -and $result.tests.Count -eq 2 -and @($result.tests | Where-Object { -not $_.passed }).Count -eq 0
    if (-not $result.passed -and $exitCode -eq 0) { $exitCode = 1 }
    if (-not $result.protected_unchanged) { $result.state = 'protected-identity-unverified' }
    $result.completed_utc = [DateTime]::UtcNow.ToString('o')
    Save-Result
    Write-Output ($result | ConvertTo-Json -Depth 8)
}
exit $exitCode
