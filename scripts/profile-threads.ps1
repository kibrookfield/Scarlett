param(
    [Parameter(Mandatory = $true)][ValidateRange(1, 2147483647)][int]$TargetProcessId,
    [ValidateRange(1, 3600)][int]$DurationSeconds = 30,
    [ValidateRange(1, 10)][int]$IntervalSeconds = 1,
    [switch]$IncludeCycles,
    [string]$OutputDirectory
)

$ErrorActionPreference = 'Stop'
if (-not ('VictoryThreadProfileNative' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class VictoryThreadProfileNative {
    [DllImport("kernel32.dll")] public static extern IntPtr OpenThread(uint access, bool inherit, uint id);
    [DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll")] public static extern int GetThreadDescription(IntPtr thread, out IntPtr text);
    [DllImport("kernel32.dll")] public static extern IntPtr LocalFree(IntPtr memory);
    [DllImport("kernel32.dll")] public static extern bool QueryThreadCycleTime(IntPtr thread, out ulong cycles);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
}
'@
}

$initialProcess = Get-Process -Id $TargetProcessId
$processStarted = $initialProcess.StartTime.ToUniversalTime()
$executable = $null
$executableHash = $null
try {
    $executable = $initialProcess.Path
    if ($executable) { $executableHash = (Get-FileHash -LiteralPath $executable -Algorithm SHA256).Hash }
} catch { Write-Warning "Executable identity unavailable: $($_.Exception.Message)" }
if (-not $OutputDirectory) {
    $OutputDirectory = Join-Path (Split-Path $PSScriptRoot -Parent) (
        'target/cpu-profiles/{0}-pid{1}' -f (Get-Date -Format 'yyyyMMdd-HHmmss-fff'), $TargetProcessId)
}
$null = New-Item -ItemType Directory -Path $OutputDirectory -Force
$OutputDirectory = (Resolve-Path -LiteralPath $OutputDirectory).Path
foreach ($name in 'metadata.json','threads.csv','process.csv','summary.csv') {
    if (Test-Path -LiteralPath (Join-Path $OutputDirectory $name)) { throw "Output directory already contains a profile: $OutputDirectory" }
}
$threadCsv = Join-Path $OutputDirectory 'threads.csv'
$processCsv = Join-Path $OutputDirectory 'process.csv'
$metadata = [ordered]@{
    ProcessId = $TargetProcessId; ProcessName = $initialProcess.ProcessName
    ProcessStartedUtc = $processStarted.ToString('o'); Executable = $executable
    ExecutableSha256 = $executableHash; ProfileStartedUtc = [DateTime]::UtcNow.ToString('o')
    DurationSeconds = $DurationSeconds; IntervalSeconds = $IntervalSeconds
    IncludeCycles = [bool]$IncludeCycles; LogicalProcessors = [Environment]::ProcessorCount
    CpuUnits = 'Core equivalents: CPU seconds / elapsed wall seconds; 1.0 means one fully occupied core.'
    Limits = 'No stack samples. Thread churn can hide CPU between snapshots; process.csv includes process-wide CPU. Cycle deltas are raw, not CPU percentages.'
}
$metadata | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $OutputDirectory 'metadata.json') -Encoding UTF8
$names = @{}

function Read-ProfileSnapshot {
    $sampleProcess = Get-Process -Id $TargetProcessId
    try {
        if ($sampleProcess.StartTime.ToUniversalTime() -ne $processStarted) { throw 'Target process ID was reused.' }
        $rows = @{}
        $ownerProcess = [uint32]0
        $windowThread = [VictoryThreadProfileNative]::GetWindowThreadProcessId(
            $sampleProcess.MainWindowHandle, [ref]$ownerProcess)
        foreach ($thread in $sampleProcess.Threads) {
            $handle = [IntPtr]::Zero
            try {
                $key = '{0}:{1}' -f $thread.Id, $thread.StartTime.Ticks
                $cycles = $null
                if (-not $names.ContainsKey($key) -or $IncludeCycles) {
                    $handle = [VictoryThreadProfileNative]::OpenThread(0x0800, $false, [uint32]$thread.Id)
                    if ($handle -ne [IntPtr]::Zero) {
                        if (-not $names.ContainsKey($key)) {
                            $text = [IntPtr]::Zero
                            try {
                                if ([VictoryThreadProfileNative]::GetThreadDescription($handle, [ref]$text) -ge 0) {
                                    $description = [Runtime.InteropServices.Marshal]::PtrToStringUni($text)
                                    if ($description) { $names[$key] = $description }
                                }
                            } finally {
                                if ($text -ne [IntPtr]::Zero) { $null = [VictoryThreadProfileNative]::LocalFree($text) }
                            }
                        }
                        if ($IncludeCycles) {
                            $value = [uint64]0
                            if ([VictoryThreadProfileNative]::QueryThreadCycleTime($handle, [ref]$value)) { $cycles = $value }
                        }
                    }
                }
                $state = $thread.ThreadState.ToString()
                $waitReason = if ($state -eq 'Wait') { $thread.WaitReason.ToString() } else { '' }
                $rows[$key] = [pscustomobject]@{
                    Id = $thread.Id; Name = $names[$key]; User = $thread.UserProcessorTime.TotalSeconds
                    Kernel = $thread.PrivilegedProcessorTime.TotalSeconds; Cycles = $cycles
                    Priority = $thread.PriorityLevel.ToString(); State = $state; WaitReason = $waitReason
                    WindowOwner = ($ownerProcess -eq $TargetProcessId -and $thread.Id -eq $windowThread)
                }
            } catch {
                # A thread can exit while its properties are read.
            } finally {
                if ($handle -ne [IntPtr]::Zero) { $null = [VictoryThreadProfileNative]::CloseHandle($handle) }
                $thread.Dispose()
            }
        }
        foreach ($key in @($names.Keys)) { if (-not $rows.ContainsKey($key)) { $names.Remove($key) } }
        [pscustomobject]@{
            Timestamp = [Diagnostics.Stopwatch]::GetTimestamp(); Utc = [DateTime]::UtcNow.ToString('o')
            Cpu = $sampleProcess.TotalProcessorTime.TotalSeconds; Threads = $rows
        }
    } finally { $sampleProcess.Dispose() }
}

$initialProcess.Dispose()
$previous = Read-ProfileSnapshot
$started = $previous.Timestamp
$totals = @{}
Write-Host "Profiling PID $TargetProcessId for $DurationSeconds seconds; output: $OutputDirectory"
try {
    while (($previous.Timestamp - $started) / [Diagnostics.Stopwatch]::Frequency -lt $DurationSeconds) {
        $remaining = $DurationSeconds - ($previous.Timestamp - $started) / [Diagnostics.Stopwatch]::Frequency
        Start-Sleep -Milliseconds ([int](1000 * [Math]::Min([double]$IntervalSeconds, [double]$remaining)))
        $current = Read-ProfileSnapshot
        $elapsed = ($current.Timestamp - $previous.Timestamp) / [Diagnostics.Stopwatch]::Frequency
        $samples = foreach ($key in $current.Threads.Keys) {
            $now = $current.Threads[$key]
            if (-not $previous.Threads.ContainsKey($key)) { continue }
            $before = $previous.Threads[$key]
            $user = [Math]::Max(0.0, $now.User - $before.User)
            $kernel = [Math]::Max(0.0, $now.Kernel - $before.Kernel)
            $cycleDelta = if ($null -ne $now.Cycles -and $null -ne $before.Cycles -and $now.Cycles -ge $before.Cycles) {
                $now.Cycles - $before.Cycles
            } else { $null }
            if (-not $totals.ContainsKey($key)) { $totals[$key] = @{ Id = $now.Id; Name = $now.Name; User = 0.0; Kernel = 0.0 } }
            $totals[$key].User += $user
            $totals[$key].Kernel += $kernel
            [pscustomobject]@{
                TimestampUtc = $current.Utc; ThreadId = $now.Id; Name = $now.Name
                ElapsedSeconds = $elapsed; UserSeconds = $user; KernelSeconds = $kernel
                CpuCores = ($user + $kernel) / $elapsed; CyclesDelta = $cycleDelta
                Priority = $now.Priority; State = $now.State; WaitReason = $now.WaitReason; WindowOwner = $now.WindowOwner
            }
        }
        @($samples) | Export-Csv -LiteralPath $threadCsv -NoTypeInformation -Append -Encoding UTF8
        $processCores = [Math]::Max(0.0, $current.Cpu - $previous.Cpu) / $elapsed
        [pscustomobject]@{
            TimestampUtc = $current.Utc; ElapsedSeconds = $elapsed; CpuCores = $processCores
            ThreadCount = $current.Threads.Count
        } | Export-Csv -LiteralPath $processCsv -NoTypeInformation -Append -Encoding UTF8
        Write-Host ('{0} process {1:F2} cores, {2} threads' -f $current.Utc, $processCores, $current.Threads.Count)
        $samples | Sort-Object CpuCores -Descending | Select-Object -First 6 ThreadId,Name,CpuCores,Priority,State,WindowOwner | Format-Table -AutoSize | Out-Host
        $previous = $current
    }
} catch {
    Write-Warning "Profiling stopped: $($_.Exception.Message)"
} finally {
    $wall = ([Diagnostics.Stopwatch]::GetTimestamp() - $started) / [Diagnostics.Stopwatch]::Frequency
    $totals.Values | ForEach-Object {
        [pscustomobject]@{ ThreadId = $_.Id; Name = $_.Name; UserSeconds = $_.User; KernelSeconds = $_.Kernel; AverageCpuCores = ($_.User + $_.Kernel) / $wall }
    } | Sort-Object AverageCpuCores -Descending | Export-Csv -LiteralPath (Join-Path $OutputDirectory 'summary.csv') -NoTypeInformation -Encoding UTF8
    Write-Host "Profile saved: $OutputDirectory"
}
