#Requires -Version 5.1
[CmdletBinding()]
param(
    [ValidateSet('check','build','test')][string]$Action = 'check',
    [ValidateSet('dev','release','diag')][string]$Profile = 'dev',
    [string[]]$Package = @(),
    [AllowEmptyString()][string[]]$CargoArgs = @(),
    [ValidateRange(0,120)][int]$WaitSeconds = 0
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'lab\owned-process.ps1')
$arguments = @($Action, '--profile', $Profile, '--jobs', '2')
foreach ($name in $Package) {
    if ($name -notmatch '^[a-zA-Z0-9][a-zA-Z0-9_-]*$') { throw "Invalid package name: '$name'." }
    $arguments += @('--package', $name)
}
foreach ($word in $CargoArgs) {
    if ($word -ceq '--') { break }
    if ($word -match '^(--(?:jobs|profile|release|config|manifest-path)(?:=|$)|-[^-]*[jr])') {
        throw 'Use the wrapper profile and two-job budget. Cargo job, profile, config and manifest overrides are reserved.'
    }
}
$arguments += $CargoArgs

$slots = @(0..3 | ForEach-Object {
    $name = if ($_ -eq 0) { 'Global\VIctory-Discrete.CargoBuild' } else { "Global\VIctory-Discrete.CargoBuild.$_" }
    [Threading.Mutex]::new($false, $name)
})
$owned = $null
$process = $null
try {
    try {
        $index = [Threading.WaitHandle]::WaitAny([Threading.WaitHandle[]]$slots, [TimeSpan]::FromSeconds($WaitSeconds))
        if ($index -ne [Threading.WaitHandle]::WaitTimeout) { $owned = $slots[$index] }
    } catch [Threading.AbandonedMutexException] {
        $owned = $slots[$_.Exception.MutexIndex]
        [Console]::Error.WriteLine('Previous build wrapper exited without releasing its gate slot. Check for a remaining Cargo process before trying again.')
        exit 75
    }
    if (-not $owned) {
        [Console]::Error.WriteLine('All four VIctory-Discrete build slots are busy. Continue other work or request a bounded -WaitSeconds.')
        exit 75
    }

    if (@(Get-Process -Name cargo -ErrorAction SilentlyContinue).Count -ge $slots.Count) {
        [Console]::Error.WriteLine('Four Cargo processes are already running, some outside this build gate. Wait for one to exit before starting another build.')
        exit 75
    }

    $cargo = Get-Command cargo.exe -CommandType Application -ErrorAction Stop | Select-Object -First 1
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $cargo.Source
    $info.WorkingDirectory = Split-Path -Parent $PSScriptRoot
    $info.UseShellExecute = $false
    $info.Arguments = (@($arguments | ForEach-Object { Quote-EyeArgument $_ }) -join ' ')
    $process = [Diagnostics.Process]::Start($info)
    if ($null -eq $process) { throw 'Cargo did not start.' }
    $process.WaitForExit()
    $code = $process.ExitCode
    if ($null -eq $code) { throw 'Cargo exited without an exit code.' }
    exit $code
} finally {
    if ($process) { $process.Dispose() }
    if ($owned) { $owned.ReleaseMutex() }
    foreach ($slot in $slots) { $slot.Dispose() }
}
