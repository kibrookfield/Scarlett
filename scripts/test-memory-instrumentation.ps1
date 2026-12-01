#Requires -Version 5.1
param(
    [Parameter(Mandatory=$true)][string]$LabRoot,
    [string]$GameExe = 'C:\GTA6\game_scarlett_master.exe',
    [ValidateRange(10,60)][int]$DurationSec = 35,
    [ValidateSet('off','on','both')][string]$Mode = 'both',
    [switch]$CopyHook,
    [switch]$RingHooks
)

$ErrorActionPreference = 'Stop'
$runner = Join-Path $LabRoot 'app\victory.exe'
$observer = Join-Path $LabRoot 'observation\vd_memory_intercept.dll'
$record = Join-Path $LabRoot ('evidence\' + [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssfffZ'))
$null = New-Item -ItemType Directory -Force -Path $record
$cache = Join-Path $env:LOCALAPPDATA 'victory\cache'
$result = [ordered]@{
    schema = 1; started_utc = [DateTime]::UtcNow.ToString('o'); completed_utc = $null
    runner = $runner; runner_sha256 = $null; observer = $observer; observer_sha256 = $null
    game = $GameExe; game_sha256 = $null; cache = $cache; duration_sec = $DurationSec
    warmup_restart = 0; copy_hook = [bool]$CopyHook; ring_hooks = [bool]$RingHooks
    phases = @(); passed = $false; error = $null
}

function Cache-State {
    @(foreach ($name in 'pipelines\known-pipelines.bin','pipelines\known-shaders.bin','pipelines\warm-done.txt','pipelines\warm-bad.txt') {
        $path = Join-Path $cache $name
        $file = Get-Item -LiteralPath $path -ErrorAction SilentlyContinue
        [pscustomobject]@{ name=$name; exists=($null -ne $file)
            length=$(if ($file) {$file.Length} else {$null})
            modified_utc=$(if ($file) {$file.LastWriteTimeUtc.ToString('o')} else {$null}) }
    })
}

function Quote-Argument([string]$Value) {
    # These controlled arguments are file paths or fixed switch/value strings.
    if ($Value.Contains('"') -or $Value.EndsWith('\')) { throw 'Unsupported argument quoting' }
    '"' + $Value + '"'
}

function Run-Phase([string]$Name) {
    $phaseDir = Join-Path $record $Name
    $null = New-Item -ItemType Directory -Force -Path $phaseDir
    $phase = [ordered]@{ mode=$Name; started_utc=[DateTime]::UtcNow.ToString('o')
        pid=$null; birth_utc=$null; stopped_by_test=$false; natural_exit=$null
        cache_before=(Cache-State); cache_after=$null; modules=@(); counters=@(); diagnostics=@()
        processing=@(); passed=$false; error=$null }
    $process = $null
    $stdout = $null
    $stderr = $null
    try {
        if (@(Get-Process victory,game_scarlett_master -ErrorAction SilentlyContinue).Count) {
            throw 'A runner/game already exists; preserve its owner and checkpoint'
        }
        $arguments = @('play',$GameExe,'--series-s','--dlss','off','--no-framegen-ready',
            '--set','VICTORY_WARMUP_RESTART=0')
        $info = New-Object Diagnostics.ProcessStartInfo
        $info.FileName = $runner
        $info.Arguments = ($arguments | ForEach-Object { Quote-Argument $_ }) -join ' '
        $info.WorkingDirectory = Split-Path -Parent $runner
        $info.UseShellExecute = $false
        $info.CreateNoWindow = $true
        $info.RedirectStandardOutput = $true
        $info.RedirectStandardError = $true
        foreach ($key in 'VIDISCRETE_INTERCEPT_DLL','VIDISCRETE_INTERCEPT_MODE','VIDISCRETE_INTERCEPT_COPY_HOOK','VIDISCRETE_INTERCEPT_RING_HOOKS','VICTORY_PLUGIN_RELOAD') {
            $info.EnvironmentVariables.Remove($key)
        }
        if ($Name -eq 'on') { $info.EnvironmentVariables['VIDISCRETE_INTERCEPT_DLL'] = $observer }
        if ($Name -eq 'on' -and $CopyHook) { $info.EnvironmentVariables['VIDISCRETE_INTERCEPT_COPY_HOOK'] = '1' }
        if ($Name -eq 'on' -and $RingHooks) { $info.EnvironmentVariables['VIDISCRETE_INTERCEPT_RING_HOOKS'] = '1' }
        $info.EnvironmentVariables['VICTORY_HOME'] = Join-Path $phaseDir 'home'
        $info.EnvironmentVariables['VICTORY_CACHE_DIR'] = $cache
        $info.EnvironmentVariables['RUST_LOG'] = 'info'
        $phase.arguments = $arguments
        $process = New-Object Diagnostics.Process
        $process.StartInfo = $info
        if (-not $process.Start()) { throw 'Runner did not start' }
        $phase.pid = $process.Id
        $phase.birth_utc = $process.StartTime.ToUniversalTime().ToString('o')
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        $deadline = [DateTime]::UtcNow.AddSeconds($DurationSec)
        if ($process.WaitForExit(3000)) { throw 'Runner exited before module census' }
        $process.Refresh()
        $phase.modules = @($process.Modules | ForEach-Object {
            [pscustomobject]@{name=$_.ModuleName; path=$_.FileName; base=$_.BaseAddress.ToInt64(); size=$_.ModuleMemorySize}
        })
        $phase.observer_module = @($phase.modules | Where-Object { $_.path -ieq $observer })
        if (($Name -eq 'on') -ne ($phase.observer_module.Count -eq 1)) {
            throw 'Loaded observer module does not match requested phase'
        }
        $left = [Math]::Max(1, [int]($deadline - [DateTime]::UtcNow).TotalMilliseconds)
        if ($process.WaitForExit($left)) { $phase.natural_exit = $process.ExitCode }
        else {
            $process.Kill()
            $phase.stopped_by_test = $true
            if (-not $process.WaitForExit(10000)) { throw 'Owned runner did not stop' }
        }
        if (-not $phase.stopped_by_test) { throw 'Runner exited before bounded deadline' }
        $phase.passed = $true
    } catch { $phase.error = $_.Exception.Message }
    finally {
        if ($null -ne $process) {
            if (-not $process.HasExited) {
                $process.Kill()
                $phase.stopped_by_test = $true
                $null = $process.WaitForExit(10000)
            }
            if ($stdout -and $stderr) {
                if ($stdout.Wait(5000) -and $stderr.Wait(5000)) {
                    [IO.File]::WriteAllText((Join-Path $phaseDir 'stdout.log'),$stdout.Result)
                    [IO.File]::WriteAllText((Join-Path $phaseDir 'stderr.log'),$stderr.Result)
                    $text = [regex]::Replace(($stdout.Result + "`n" + $stderr.Result),([char]27 + '\[[0-9;]*m'),'')
                    $lines = $text -split "`r?`n"
                    $phase.counters = @($lines | Where-Object { $_ -match 'native interception counters' })
                    $phase.diagnostics = @($lines | Where-Object { $_ -match 'native interception diagnostics' })
                    $phase.processing = @($lines | Where-Object { $_ -match 'native metadata processing' })
                    $phase.copy_hook_installed = $text.Contains('native transient copy hook installed before title execution')
                    $phase.ring_hooks_installed = $text.Contains('native transient ring hooks installed before title execution')
                    $phase.warmup = @($lines | Where-Object { $_ -match 'warm|cache|pipeline' } | Select-Object -First 100)
                    $phase.frames = @($lines | Where-Object { $_ -match 'frame presented|frame.*(ms|fps)|native interception counters' } | Select-Object -Last 50)
                    if ($Name -eq 'on' -and ($phase.diagnostics.Count -lt 2 -or $phase.processing.Count -lt 2)) {
                        $phase.passed = $false
                        $phase.error = 'Insufficient native/processing snapshots'
                    }
                    if ($Name -eq 'on' -and $CopyHook -and (-not $phase.copy_hook_installed -or
                        -not @($phase.processing | Where-Object { $_ -match 'copy_site_events=[1-9][0-9]*' }).Count)) {
                        $phase.passed = $false
                        $phase.error = 'Qualified copy hook was not installed and observed executing'
                    }
                    if ($Name -eq 'on' -and $RingHooks -and (-not $phase.ring_hooks_installed -or
                        -not @($phase.processing | Where-Object { $_ -match 'ring_p1_events=[1-9][0-9]*' }).Count -or
                        -not @($phase.processing | Where-Object { $_ -match 'ring_p2_events=[1-9][0-9]*' }).Count)) {
                        $phase.passed = $false
                        $phase.error = 'Both qualified ring-copy paths were not observed executing'
                    }
                } else { $phase.passed=$false; $phase.error='Output pipes did not close' }
            }
            $process.Dispose()
        }
        $phase.cache_after = Cache-State
        $phase.completed_utc = [DateTime]::UtcNow.ToString('o')
        [IO.File]::WriteAllText((Join-Path $phaseDir 'result.json'),($phase | ConvertTo-Json -Depth 8))
    }
    [pscustomobject]$phase
}

try {
    foreach ($file in $runner,$observer,$GameExe) {
        if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { throw "Missing file: $file" }
    }
    $result.runner_sha256 = (Get-FileHash -LiteralPath $runner).Hash
    $result.observer_sha256 = (Get-FileHash -LiteralPath $observer).Hash
    $result.game_sha256 = (Get-FileHash -LiteralPath $GameExe).Hash
    $modes = if ($Mode -eq 'both') { @('off','on') } else { @($Mode) }
    foreach ($name in $modes) {
        $phase = Run-Phase $name
        $result.phases += $phase
        if (-not $phase.passed) { throw "$name phase failed: $($phase.error)" }
    }
    $result.passed = $true
} catch { $result.error = $_.Exception.Message }
finally {
    $result.completed_utc = [DateTime]::UtcNow.ToString('o')
    [IO.File]::WriteAllText((Join-Path $record 'result.json'),($result | ConvertTo-Json -Depth 10))
}
Write-Output "Evidence: $record"
[pscustomobject]@{ passed=$result.passed; error=$result.error
    runner_sha256=$result.runner_sha256; observer_sha256=$result.observer_sha256
    phases=@($result.phases | Select-Object mode,pid,birth_utc,passed,error) } | ConvertTo-Json -Depth 5
if (-not $result.passed) { exit 1 }
