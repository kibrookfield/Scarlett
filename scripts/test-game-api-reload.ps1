#Requires -Version 5.1
param(
    [Parameter(Mandatory = $true)][string]$ArtifactRoot,
    [Parameter(Mandatory = $true)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$ExpectedManifestSha256,
    [string]$TitlePath = 'C:\GTA6\game_scarlett_master.exe',
    [string]$CacheDirectory = (Join-Path $env:LOCALAPPDATA 'victory\cache'),
    [ValidateRange(150, 180)][int]$TimeoutSec = 170,
    [switch]$ValidateOnly
)

$ErrorActionPreference = 'Stop'
$ArtifactRoot = (Resolve-Path -LiteralPath $ArtifactRoot).ProviderPath
if ($ArtifactRoot.TrimEnd('\') -eq [IO.Path]::GetPathRoot($ArtifactRoot).TrimEnd('\')) { throw 'ArtifactRoot must be a named pack directory.' }
$ArtifactRoot = $ArtifactRoot.TrimEnd('\')
$TitlePath = [IO.Path]::GetFullPath($TitlePath)
$CacheDirectory = [IO.Path]::GetFullPath($CacheDirectory)
$manifestPath = Join-Path $ArtifactRoot 'manifest.json'
$manifestHash = (Get-FileHash -LiteralPath $manifestPath -Algorithm SHA256).Hash
if ($manifestHash -ne $ExpectedManifestSha256) { throw 'Artifact manifest differs from the trusted pack.' }
$manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
$required = @('victory.exe', 'game-api-1.dll', 'game-api-2.dll')
$files = @{}
foreach ($file in $manifest.files) {
    $name = [string]$file.name
    if ($required -notcontains $name -or $files.ContainsKey($name)) { throw "Unexpected or duplicate artifact: $name" }
    $path = [IO.Path]::GetFullPath((Join-Path $ArtifactRoot $name))
    if ([IO.Path]::GetDirectoryName($path) -ne $ArtifactRoot) { throw 'Artifact escapes pack directory.' }
    $item = Get-Item -LiteralPath $path
    if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw "Artifact is not a regular file: $name" }
    $hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
    if ($hash -ne [string]$file.sha256 -or $item.Length -ne [long]$file.size) { throw "Artifact hash or size mismatch: $name" }
    $generation = 0
    $blake3 = $null
    if ($name -ne 'victory.exe') {
        $generation = [int]$file.generation
        $blake3 = [string]$file.blake3
        if ($name -ne "game-api-$generation.dll" -or $generation -notin @(1, 2) -or $blake3 -notmatch '^[0-9a-fA-F]{64}$') {
            throw "Invalid payload identity: $name"
        }
    }
    $files[$name] = [ordered]@{ name = $name; path = $path; size = $item.Length; sha256 = $hash; generation = $generation; blake3 = $blake3 }
}
if ($files.Count -ne $required.Count) { throw 'Manifest must bind exactly the runner and both payloads.' }
if ($ValidateOnly) {
    [ordered]@{ state = 'artifacts-verified-only'; native_executed = $false; manifest_sha256 = $manifestHash; files = @($files.Values) } | ConvertTo-Json -Depth 6
    return
}
for ($ancestor = $ArtifactRoot; $ancestor; $ancestor = [IO.Path]::GetDirectoryName($ancestor)) {
    if (Test-Path -LiteralPath (Join-Path $ancestor '.victory-root')) { throw 'Game execution evidence must be outside source repositories.' }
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

function File-Identity([string]$Path) {
    $item = Get-Item -LiteralPath $Path
    if ($item.PSIsContainer) { throw "Expected a file: $Path" }
    [ordered]@{ path = $item.FullName; size = $item.Length; sha256 = (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash }
}

function Plugin-Snapshot {
    @($pluginRoots | ForEach-Object {
        if (Test-Path -LiteralPath $_ -PathType Container) {
            Get-ChildItem -LiteralPath $_ -File -Force | ForEach-Object {
                $identity = File-Identity $_.FullName
                $identity['protected'] = $_.Name -match '\.(dll|asi|image|ini|toml|cfg|config)$' -or
                    ($_.Name -match '(controls|input|settings|config)' -and $_.Extension -in @('.txt', '.json', '.xml'))
                $identity
            }
        }
    } | Sort-Object path)
}

function Child-Identity {
    $child.Refresh()
    if ($child.HasExited) { throw "Owned runner exited: $($child.ExitCode)" }
    [ordered]@{
        pid = $child.Id
        start_utc = $child.StartTime.ToUniversalTime().ToString('o')
        path = $child.MainModule.FileName
        sha256 = (Get-FileHash -LiteralPath $child.MainModule.FileName -Algorithm SHA256).Hash
    }
}

function Save-Result { $result | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $resultPath -Encoding ascii }

function Assert-Running {
    if ($clock.Elapsed.TotalSeconds -ge $TimeoutSec) { throw 'Target not observed before the bounded game-test deadline.' }
    $child.Refresh()
    if ($child.HasExited) { throw "Runner exited before completing the proof: $($child.ExitCode)" }
    if ($child.Id -ne $result.runner_before.pid -or $child.StartTime.ToUniversalTime().ToString('o') -ne $result.runner_before.start_utc) {
        throw 'Owned runner identity changed.'
    }
}

function Record-Line([string]$Line) {
    foreach ($generation in 1..2) {
        $payload = $files["game-api-$generation.dll"]
        if ($Line.Contains('API payload generation published') -and $Line.Contains($sourceName) -and
            $Line.IndexOf(('hash=' + $payload.blake3), [StringComparison]::OrdinalIgnoreCase) -ge 0 -and
            ($generation -eq 1 -or $state.updated_two)) {
            $key = 'publication_' + $generation
            if (-not $state[$key]) {
                $state[$key] = $true
                $receipts.Add([ordered]@{ kind = $key; elapsed_ms = $clock.ElapsedMilliseconds; line = $Line })
            }
        }
        $marker = "VD_GAME_API_RELOAD generation=$generation XMemMapPhysicalPages completed"
        if ($Line.Contains($marker) -and ($generation -eq 1 -or $state.updated_two)) {
            $key = 'consumed_' + $generation
            if (-not $state[$key]) {
                $state[$key] = $true
                $receipts.Add([ordered]@{ kind = $key; elapsed_ms = $clock.ElapsedMilliseconds; line = $Line })
            }
        }
    }
    if ($state.malformed_written -and -not $state.rejected -and $Line.Contains($sourceName) -and
        $Line.Contains('API payload rejected; active generation retained')) {
        $state.rejected = $true
        $state.rejected_at = $clock.ElapsedMilliseconds
        $receipts.Add([ordered]@{ kind = 'malformed-rejected-active-route-retained'; elapsed_ms = $state.rejected_at; line = $Line })
    }
}

function Read-NewLog {
    if ($null -eq $script:reader) {
        $hostLogFiles = @(Get-ChildItem -LiteralPath $homeLogs -Filter '*.log' -File -ErrorAction SilentlyContinue)
        if ($hostLogFiles.Count -gt 1) { throw 'Private home produced ambiguous host logs.' }
        if (-not $hostLogFiles.Count) { return }
        $result.host_log = $hostLogFiles[0].FullName
        $stream = [IO.File]::Open($result.host_log, 'Open', 'Read', 'ReadWrite')
        $script:reader = New-Object IO.StreamReader($stream)
    }
    for ($chunk = 0; $chunk -lt 32; $chunk++) {
        $n = $script:reader.Read($logBuffer, 0, $logBuffer.Length)
        if ($n -eq 0) { break }
        $text = $script:carry + [string]::new($logBuffer, 0, $n)
        $lines = $text -split "`n"
        $script:carry = $lines[$lines.Count - 1]
        for ($i = 0; $i -lt $lines.Count - 1; $i++) { Record-Line $lines[$i].TrimEnd("`r") }
        if ($script:carry.Length -gt 4096) { $script:carry = $script:carry.Substring($script:carry.Length - 4096) }
    }
}

function Replace-Owned([byte[]]$Bytes, [string]$ExpectedPreviousHash, [string]$ExpectedNewHash) {
    if ((Get-FileHash -LiteralPath $sourcePath -Algorithm SHA256).Hash -ne $ExpectedPreviousHash) { throw 'Owned source changed unexpectedly before replacement.' }
    $hasher = [Security.Cryptography.SHA256]::Create()
    try { $bytesHash = ([BitConverter]::ToString($hasher.ComputeHash($Bytes))).Replace('-', '') }
    finally { $hasher.Dispose() }
    if ($bytesHash -ne $ExpectedNewHash) { throw 'Replacement bytes differ from the trusted candidate.' }
    if (Test-Path -LiteralPath $pendingPath) { throw 'Owned pending path is unexpectedly occupied.' }
    [IO.File]::WriteAllBytes($pendingPath, $Bytes)
    [IO.File]::Replace($pendingPath, $sourcePath, [NullString]::Value)
    $after = (Get-FileHash -LiteralPath $sourcePath -Algorithm SHA256).Hash
    $result.owned_file_operations += [ordered]@{ kind = 'replace'; path = $sourcePath; before_sha256 = $ExpectedPreviousHash; after_sha256 = $after }
    if ($after -ne $ExpectedNewHash) { throw 'Installed candidate differs after atomic replacement.' }
}

function Remove-OwnedFile([string]$Path, [string[]]$AllowedHashes) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    $full = [IO.Path]::GetFullPath($Path)
    if ($pluginRoots -notcontains [IO.Path]::GetDirectoryName($full)) { throw "Cleanup path escaped named plugin roots: $full" }
    $item = Get-Item -LiteralPath $full
    if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw "Cleanup refuses nonregular file: $full" }
    $hash = (Get-FileHash -LiteralPath $full -Algorithm SHA256).Hash
    if ($AllowedHashes -notcontains $hash) {
        $result.owned_file_operations += [ordered]@{ kind = 'cleanup-preserved'; path = $full; sha256 = $hash; removed = $false }
        throw "Cleanup preserves unexpectedly changed file: $full"
    }
    Remove-Item -LiteralPath $full -Force
    $removed = -not (Test-Path -LiteralPath $full)
    $result.owned_file_operations += [ordered]@{ kind = 'cleanup'; path = $full; sha256 = $hash; removed = $removed }
    if (-not $removed) { throw "Owned file still exists after cleanup: $full" }
}

$nonce = [guid]::NewGuid().ToString('N')
$resultDirectory = Join-Path $ArtifactRoot ('_results\' + $nonce)
New-Item -ItemType Directory -Path $resultDirectory | Out-Null
$resultPath = Join-Path $resultDirectory 'result.json'
$runHome = Join-Path $resultDirectory 'home'
$homeLogs = Join-Path $runHome 'logs'
$data = Join-Path $resultDirectory 'data'
foreach ($directory in @($homeLogs, $data)) { New-Item -ItemType Directory -Path $directory | Out-Null }
$titleDirectory = [IO.Path]::GetDirectoryName($TitlePath)
$pluginRoots = @((Join-Path $titleDirectory 'plugins'), (Join-Path $titleDirectory 'asi'))
$sourceName = 'vd-p0004-' + $nonce + '.reload.dll'
$sourcePath = Join-Path $pluginRoots[0] $sourceName
$pendingPath = Join-Path $pluginRoots[0] ($sourceName + '.pending')
$stdoutPath = Join-Path $resultDirectory 'runner.out'
$stderrPath = Join-Path $resultDirectory 'runner.err'
$malformed = [Text.Encoding]::ASCII.GetBytes('P0004 intentionally malformed candidate; preserve active route.')
$sha = [Security.Cryptography.SHA256]::Create()
try { $malformedHash = ([BitConverter]::ToString($sha.ComputeHash($malformed))).Replace('-', '') }
finally { $sha.Dispose() }
$allowedSourceHashes = @($files['game-api-1.dll'].sha256, $files['game-api-2.dll'].sha256, $malformedHash)
$allowedShadowHashes = @($files['game-api-1.dll'].sha256, $files['game-api-2.dll'].sha256)
$receipts = New-Object 'Collections.Generic.List[object]'
$state = @{ publication_1 = $false; consumed_1 = $false; publication_2 = $false; consumed_2 = $false; updated_two = $false; malformed_written = $false; rejected = $false; rejected_at = 0 }
$result = [ordered]@{
    schema = 1; purpose = 'Forwarding-only real-game HLE automatic reload proof; no observer replacement'
    started_utc = [DateTime]::UtcNow.ToString('o'); completed_utc = $null; passed = $false; state = 'preflight'; failure = $null
    wrapper_sha256 = (Get-FileHash -LiteralPath $PSCommandPath -Algorithm SHA256).Hash
    artifact_root = $ArtifactRoot; manifest_sha256 = $manifestHash; files = @($files.Values)
    title_before = $null; title_after = $null; runner_before = $null; runner_after = $null
    deadline_seconds = $TimeoutSec; minimum_runner_lifetime_seconds = 30; elapsed_ms = 0; arguments = @(); host_log = $null; stdout = $stdoutPath; stderr = $stderrPath
    owned_source = $sourcePath; source_created = $false; plugin_directory_created = $false; plugin_directory_removed = $false; owned_file_operations = @()
    plugin_before = @(); plugin_after = @(); plugin_changes = @(); protected_plugin_changes = @(); receipts = @(); alive_after_rejection = $false
    window_handle = $null; window_title = $null; child_stopped = $false; cleanup_errors = @()
    scope = 'Two completed-call markers prove adoption; rejection log alone does not prove fresh post-rejection consumption.'
}
$child = $null
$childStarted = $false
$sourceCreated = $false
$pluginSnapshotTaken = $false
$pluginDirectoryCreated = $false
$runnerStartedAtMilliseconds = 0
$stdoutStream = $null
$stderrStream = $null
$stdoutCopy = $null
$stderrCopy = $null
$script:reader = $null
$script:carry = ''
$logBuffer = New-Object char[] 65536
$clock = [Diagnostics.Stopwatch]::StartNew()
$beforePaths = @{}
$beforeProtected = @{}

try {
    if (-not (Test-Path -LiteralPath $TitlePath -PathType Leaf)) { throw 'Configured title does not exist.' }
    if (-not (Test-Path -LiteralPath $CacheDirectory -PathType Container)) { throw 'Configured reusable cache directory does not exist.' }
    $existing = @(Get-Process -Name 'victory', 'game_scarlett_master' -ErrorAction SilentlyContinue)
    if ($existing.Count) { $result.state = 'blocked-existing-game'; throw 'Another victory or game_scarlett_master process exists; no process was touched.' }
    foreach ($root in $pluginRoots) {
        if (Test-Path -LiteralPath $root -PathType Container) {
            $other = @(Get-ChildItem -LiteralPath $root -File -Force | Where-Object { $_.Name -like '*.reload.dll' -or $_.Name -like '*.reload.asi' })
            if ($other.Count) { $result.state = 'blocked-existing-payload'; throw 'Another reload payload already exists; no plugin was changed.' }
        }
    }
    $result.title_before = File-Identity $TitlePath
    $result.plugin_before = @(Plugin-Snapshot)
    $pluginSnapshotTaken = $true
    foreach ($file in $result.plugin_before) {
        $beforePaths[$file.path] = $file.sha256
        $beforeProtected[$file.path] = $file.protected
    }
    if (-not (Test-Path -LiteralPath $pluginRoots[0])) {
        New-Item -ItemType Directory -Path $pluginRoots[0] | Out-Null
        $pluginDirectoryCreated = $true
        $result.plugin_directory_created = $true
    }
    if ((Test-Path -LiteralPath $sourcePath) -or (Test-Path -LiteralPath $pendingPath)) { throw 'Nonce plugin path is unexpectedly occupied.' }
    $sourceCreated = $true
    [IO.File]::Copy($files['game-api-1.dll'].path, $sourcePath, $false)
    $result.source_created = $true
    if ((Get-FileHash -LiteralPath $sourcePath -Algorithm SHA256).Hash -ne $files['game-api-1.dll'].sha256) { throw 'Copied first payload hash mismatch.' }
    $result.owned_file_operations += [ordered]@{ kind = 'install'; path = $sourcePath; before_sha256 = $null; after_sha256 = $files['game-api-1.dll'].sha256 }
    $arguments = @('play', $TitlePath, '--series-s', '--dlss', 'off', '--no-framegen-ready',
        '--set', 'VICTORY_WARMUP_RESTART=0', '--set', 'VICTORY_PLUGIN_RELOAD=1',
        '--set', ('VICTORY_HOME=' + $runHome), '--set', ('VICTORY_CACHE_DIR=' + $CacheDirectory), '--set', ('VICTORY_DATA_DIR=' + $data))
    $result.arguments = $arguments
    $info = New-Object Diagnostics.ProcessStartInfo
    $info.FileName = $files['victory.exe'].path
    $info.Arguments = ($arguments | ForEach-Object { Quote-Native $_ }) -join ' '
    $info.WorkingDirectory = $resultDirectory
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    foreach ($key in @($info.EnvironmentVariables.Keys)) {
        if ($key -match '^(VICTORY_|VIDISCRETE_)') { $info.EnvironmentVariables.Remove($key) }
    }
    $info.EnvironmentVariables['VICTORY_HOME'] = $runHome
    $info.EnvironmentVariables['RUST_LOG'] = 'info'
    $info.EnvironmentVariables['NO_COLOR'] = '1'
    if ($clock.Elapsed.TotalSeconds -ge ($TimeoutSec - 5)) { throw 'Preflight exhausted the bounded game-test deadline.' }
    $child = New-Object Diagnostics.Process
    $child.StartInfo = $info
    $stdoutStream = [IO.File]::Create($stdoutPath)
    $stderrStream = [IO.File]::Create($stderrPath)
    if (-not $child.Start()) { throw 'Owned runner could not start.' }
    $childStarted = $true
    $runnerStartedAtMilliseconds = $clock.ElapsedMilliseconds
    $stdoutCopy = $child.StandardOutput.BaseStream.CopyToAsync($stdoutStream)
    $stderrCopy = $child.StandardError.BaseStream.CopyToAsync($stderrStream)
    $result.runner_before = Child-Identity
    if ($result.runner_before.path -ne $files['victory.exe'].path -or $result.runner_before.sha256 -ne $files['victory.exe'].sha256) {
        throw 'Started process does not match pinned runner.'
    }
    $result.state = 'waiting-first-generation'
    Save-Result
    while ($true) {
        Assert-Running
        Read-NewLog
        if (-not $state.updated_two -and $state.publication_1 -and $state.consumed_1) {
            Replace-Owned ([IO.File]::ReadAllBytes($files['game-api-2.dll'].path)) $files['game-api-1.dll'].sha256 $files['game-api-2.dll'].sha256
            $state.updated_two = $true
            $result.state = 'waiting-second-generation'
            $receipts.Add([ordered]@{ kind = 'second-candidate-written'; elapsed_ms = $clock.ElapsedMilliseconds })
            Save-Result
        }
        if (-not $state.malformed_written -and $state.publication_2 -and $state.consumed_2) {
            Replace-Owned $malformed $files['game-api-2.dll'].sha256 $malformedHash
            $state.malformed_written = $true
            $result.state = 'waiting-malformed-rejection'
            $receipts.Add([ordered]@{ kind = 'malformed-candidate-written'; elapsed_ms = $clock.ElapsedMilliseconds; sha256 = $malformedHash })
            Save-Result
        }
        if ($state.rejected -and ($clock.ElapsedMilliseconds - $state.rejected_at) -ge 5000 -and
            ($clock.ElapsedMilliseconds - $runnerStartedAtMilliseconds) -ge 30000) {
            $result.alive_after_rejection = $true
            $result.runner_after = Child-Identity
            if (($result.runner_before | ConvertTo-Json -Compress) -ne ($result.runner_after | ConvertTo-Json -Compress)) { throw 'Final runner identity differs.' }
            $result.window_handle = $child.MainWindowHandle.ToInt64()
            $result.window_title = $child.MainWindowTitle
            $result.state = 'proof-passed'
            $result.passed = $true
            break
        }
        Start-Sleep -Milliseconds 100
    }
} catch {
    $result.failure = $_.Exception.Message
    if ($result.state -notlike 'blocked-*') { $result.state = 'failed-or-not-observed' }
    $result.passed = $false
} finally {
    if ($childStarted) {
        try {
            if (-not $child.HasExited) { $child.Kill() }
            if (-not $child.WaitForExit(5000)) { throw 'Owned child termination was not confirmed.' }
            $result.child_stopped = $true
        } catch { $result.cleanup_errors += $_.Exception.Message }
        foreach ($task in @($stdoutCopy, $stderrCopy)) {
            try { if ($task -and -not $task.Wait(5000)) { throw 'Owned output capture did not finish.' } }
            catch { $result.cleanup_errors += $_.Exception.Message }
        }
    }
    if ($script:reader) { $script:reader.Dispose() }
    if ($stdoutStream) { $stdoutStream.Dispose() }
    if ($stderrStream) { $stderrStream.Dispose() }
    if (-not $childStarted -or $result.child_stopped) {
        if ($sourceCreated) {
            foreach ($path in @($sourcePath, $pendingPath)) {
                try { Remove-OwnedFile $path $allowedSourceHashes }
                catch { $result.cleanup_errors += $_.Exception.Message }
            }
        }
        if ($childStarted) {
            foreach ($root in $pluginRoots) {
                if (-not (Test-Path -LiteralPath $root -PathType Container)) { continue }
                foreach ($file in @(Get-ChildItem -LiteralPath $root -File -Force -Filter ('.victory-reload-' + $child.Id + '-*.image'))) {
                    if ($beforePaths.ContainsKey($file.FullName)) { continue }
                    try { Remove-OwnedFile $file.FullName $allowedShadowHashes }
                    catch { $result.cleanup_errors += $_.Exception.Message }
                }
            }
        }
    } else { $result.cleanup_errors += 'Preserved owned payload/shadows because child exit was not confirmed.' }
    if ($child) { $child.Dispose() }
    try {
        $result.plugin_after = @(Plugin-Snapshot)
        $afterPaths = @{}
        foreach ($file in $result.plugin_after) { $afterPaths[$file.path] = $file.sha256 }
        if ($pluginSnapshotTaken) {
            foreach ($path in $beforePaths.Keys) {
                if (-not $afterPaths.ContainsKey($path) -or $afterPaths[$path] -ne $beforePaths[$path]) {
                    $result.plugin_changes += [ordered]@{ path = $path; kind = 'changed-or-missing'; protected = $beforeProtected[$path] }
                    if ($beforeProtected[$path]) { $result.protected_plugin_changes += $path }
                }
            }
            foreach ($path in $afterPaths.Keys) {
                if (-not $beforePaths.ContainsKey($path)) {
                    $executable = $path -match '\.(dll|asi|image)$'
                    $result.plugin_changes += [ordered]@{ path = $path; kind = 'new'; protected = $executable }
                    if ($executable) { $result.protected_plugin_changes += $path }
                }
            }
        }
        if ($result.protected_plugin_changes.Count) { throw 'Protected plugin/config changes or unknown executable files are preserved in evidence.' }
        if ($pluginDirectoryCreated -and (Test-Path -LiteralPath $pluginRoots[0])) {
            $directory = [IO.Path]::GetFullPath($pluginRoots[0])
            if ([IO.Path]::GetDirectoryName($directory) -ne $titleDirectory -or
                ((Get-Item -LiteralPath $directory).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                throw 'Created plugin directory identity changed before cleanup.'
            }
            if (@(Get-ChildItem -LiteralPath $directory -Force).Count -eq 0) {
                [IO.Directory]::Delete($directory, $false)
                $result.plugin_directory_removed = -not (Test-Path -LiteralPath $directory)
                if (-not $result.plugin_directory_removed) { throw 'Created empty plugin directory remains after cleanup.' }
            }
        }
    } catch { $result.cleanup_errors += $_.Exception.Message }
    if ($result.title_before) {
        try {
            $result.title_after = File-Identity $TitlePath
            if ($result.title_after.sha256 -ne $result.title_before.sha256 -or $result.title_after.size -ne $result.title_before.size) { throw 'Title identity changed.' }
        } catch { $result.cleanup_errors += $_.Exception.Message }
    }
    if ($result.cleanup_errors.Count) {
        $result.passed = $false
        $result.state = 'cleanup-unverified'
        $result.failure = ($result.failure, ($result.cleanup_errors -join '; ') | Where-Object { $_ }) -join '; '
    }
    $result.receipts = @($receipts.ToArray())
    $result.elapsed_ms = $clock.ElapsedMilliseconds
    $result.completed_utc = [DateTime]::UtcNow.ToString('o')
    Save-Result
    Write-Output "Game reload result: $resultPath"
}
if (-not $result.passed) { throw $result.failure }
