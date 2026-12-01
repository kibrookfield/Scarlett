#Requires -Version 5.1
$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ('vd-build-fixture-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $root
$tools = Split-Path -Parent $PSScriptRoot
. (Join-Path $tools 'lab\owned-process.ps1')
$windowsPowerShell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$shell = (Get-Process -Id $PID).Path
$checks = 0
function Check($value, [string]$label) {
    if (-not $value) { throw "Failed: $label" }
    $script:checks++
}
$fixture = @'
using System;
using System.IO;
using System.Text;
using System.Threading;
public static class FakeCargo {
    public static int Main(string[] args) {
        string root = Environment.GetEnvironmentVariable("VD_FIXTURE_ROOT");
        string mode = Environment.GetEnvironmentVariable("VD_FIXTURE_MODE");
        string receiptName = mode == "orphan-parent" ? mode + "-" + System.Diagnostics.Process.GetCurrentProcess().Id : mode;
        using (var receipt = File.CreateText(Path.Combine(root, receiptName + ".argv"))) {
            receipt.WriteLine(Convert.ToBase64String(Encoding.UTF8.GetBytes(Environment.CurrentDirectory)));
            foreach (string arg in args) receipt.WriteLine(Convert.ToBase64String(Encoding.UTF8.GetBytes(arg)));
        }
        if (mode.StartsWith("hold") || mode == "orphan-parent") {
            string prefix = mode.StartsWith("hold") ? "" : "orphan-";
            File.WriteAllText(Path.Combine(root, receiptName + ".ready"), "ready");
            for (int i = 0; i < 1000 && !File.Exists(Path.Combine(root, prefix + "release")); i++) Thread.Sleep(20);
            if (!File.Exists(Path.Combine(root, prefix + "release"))) return 98;
        }
        return mode == "failure" ? 37 : 0;
    }
}
'@
$fixtureSource = Join-Path $root 'cargo.cs'
$stub = Join-Path $root 'cargo.exe'
[IO.File]::WriteAllText($fixtureSource, $fixture)
$compiler = Join-Path $root 'compile.ps1'
@'
param($Source,$Output)
$ErrorActionPreference='Stop'
Add-Type -Path $Source -OutputAssembly $Output -OutputType ConsoleApplication
'@ | Set-Content -LiteralPath $compiler -Encoding ASCII
$invoke = Join-Path $root 'invoke.ps1'
@'
param($Build,$Mode)
switch ($Mode) {
    'argv' { & $Build -Action test -Profile diag -Package @('victory','victory-core') -CargoArgs @('--locked','--','with space','she said "x"','', 'ends\', '--jobs=9') }
    'bad-jobs' { & $Build -CargoArgs @('-qj8') }
    'bad-long' { & $Build -CargoArgs @('--jobs=8') }
    'bad-profile' { & $Build -CargoArgs @('--profile=release') }
    'bad-config' { & $Build -CargoArgs @('--config','build.jobs=8') }
    'busy-wait' { & $Build -WaitSeconds 1 }
    'orphan-parent' {
        $ids = foreach ($n in 1..4) {
            $info = [Diagnostics.ProcessStartInfo]::new((Join-Path $env:VD_FIXTURE_ROOT 'cargo.exe'))
            $info.UseShellExecute = $false
            $info.CreateNoWindow = $true
            ([Diagnostics.Process]::Start($info)).Id
        }
        [IO.File]::WriteAllText((Join-Path $env:VD_FIXTURE_ROOT 'orphan-pid'), ($ids -join ' '))
        [Environment]::Exit(0)
    }
    default { & $Build -Package victory-core }
}
exit $LASTEXITCODE
'@ | Set-Content -LiteralPath $invoke -Encoding ASCII

function Start-Fixture([string]$Build, [string]$Mode) {
    $info = [Diagnostics.ProcessStartInfo]::new($shell)
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.Arguments = (@(@('-NoProfile','-File',$invoke,$Build,$Mode) | ForEach-Object { Quote-EyeArgument $_ }) -join ' ')
    $info.EnvironmentVariables['PATH'] = $root + ';' + $env:PATH
    $info.EnvironmentVariables['VD_FIXTURE_ROOT'] = $root
    $info.EnvironmentVariables['VD_FIXTURE_MODE'] = $Mode
    [Diagnostics.Process]::Start($info)
}
function Run-Fixture([string]$Build, [string]$Mode) {
    $child = Start-Fixture $Build $Mode
    try { Wait-LabOwnedExit -Process $child -TimeoutMilliseconds 15000 }
    finally { $child.Dispose() }
}

$holders = @()
try {
    & $windowsPowerShell -NoProfile -File $compiler $fixtureSource $stub
    Check ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $stub -PathType Leaf)) 'fake native Cargo compiled'
    $builds = foreach ($name in 'export one','export two') {
        $directory = Join-Path $root "$name\tools"
        $null = New-Item -ItemType Directory -Path (Join-Path $directory 'lab') -Force
        Copy-Item -LiteralPath (Join-Path $tools 'lab\owned-process.ps1') -Destination (Join-Path $directory 'lab')
        Copy-Item -LiteralPath (Join-Path $tools 'build.ps1') -Destination $directory
        Join-Path $directory 'build.ps1'
    }
    Check ((Run-Fixture $builds[0] 'argv') -eq 0) 'exact native argument run succeeds'
    $observed = @(Get-Content -LiteralPath (Join-Path $root 'argv.argv') | ForEach-Object {
        [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($_))
    })
    $expected = @((Join-Path $root 'export one'), 'test','--profile','diag','--jobs','2','--package','victory','--package','victory-core','--locked','--','with space','she said "x"','','ends\','--jobs=9')
    Check (($observed -join [char]1) -ceq ($expected -join [char]1)) 'cwd, profile, job cap, quoted and empty args are exact'
    foreach ($mode in 'bad-jobs','bad-long','bad-profile','bad-config') {
        Check ((Run-Fixture $builds[0] $mode) -ne 0 -and -not (Test-Path -LiteralPath (Join-Path $root "$mode.argv"))) "$mode rejected before Cargo"
    }
    $holders = @(1..4 | ForEach-Object { Start-Fixture $builds[$_ % 2] "hold$_" })
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $readyFiles = @(1..4 | ForEach-Object { Join-Path $root "hold$_.ready" })
    while (@($readyFiles | Where-Object { -not (Test-Path -LiteralPath $_) }).Count -and $clock.Elapsed.TotalSeconds -lt 10) { Start-Sleep -Milliseconds 30 }
    Check (@($readyFiles | Where-Object { Test-Path -LiteralPath $_ }).Count -eq 4 -and @($holders | Where-Object HasExited).Count -eq 0) 'four builds across two exports run at once'
    Check ((Run-Fixture $builds[1] 'busy') -eq 75 -and -not (Test-Path -LiteralPath (Join-Path $root 'busy.argv'))) 'fifth build fails fast without starting Cargo'
    Check ((Run-Fixture $builds[1] 'busy-wait') -eq 75 -and -not (Test-Path -LiteralPath (Join-Path $root 'busy-wait.argv'))) 'bounded gate wait stops without starting Cargo'
    [IO.File]::WriteAllText((Join-Path $root 'release'), 'release')
    Check (@($holders | Where-Object { (Wait-LabOwnedExit -Process $_ -TimeoutMilliseconds 15000) -ne 0 }).Count -eq 0) 'holding wrappers release after their children exit'
    Check ((Run-Fixture $builds[1] 'failure') -eq 37) 'native failure exit passes through'
    Check ((Run-Fixture $builds[0] 'after') -eq 0) 'failure releases budget'
    Check ((Run-Fixture $builds[0] 'orphan-parent') -eq 0) 'fixture wrapper exits leaving four Cargo processes alive'
    $orphans = @((Get-Content -LiteralPath (Join-Path $root 'orphan-pid') -Raw).Split(' ') | ForEach-Object { Get-Process -Id ([int]$_) })
    try {
        Check ((Run-Fixture $builds[1] 'orphan-blocked') -eq 75 -and -not (Test-Path -LiteralPath (Join-Path $root 'orphan-blocked.argv'))) 'four Cargo processes outside the gate block a new build'
        [IO.File]::WriteAllText((Join-Path $root 'orphan-release'), 'release')
        Check (@($orphans | Where-Object { -not $_.WaitForExit(15000) }).Count -eq 0) 'orphans exit by their own fixture signal'
        Check ((Run-Fixture $builds[1] 'after-orphan') -eq 0) 'budget can be used after surviving Cargo exits'
    } finally { foreach ($orphan in $orphans) { $orphan.Dispose() } }
    'Build wrapper checks passed: '+$checks
} finally {
    [IO.File]::WriteAllText((Join-Path $root 'orphan-release'), 'release')
    [IO.File]::WriteAllText((Join-Path $root 'release'), 'release')
    foreach ($holder in @($holders)) {
        if ($holder) {
            $null = $holder.WaitForExit(25000)
            $holder.Dispose()
        }
    }
    $resolved = (Resolve-Path -LiteralPath $root).ProviderPath
    $temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
    if ((Split-Path -Parent $resolved) -ine $temp -or (Split-Path -Leaf $resolved) -notmatch '^vd-build-fixture-[a-f0-9]{32}$') { throw 'Unexpected fixture cleanup path.' }
    Remove-Item -LiteralPath $resolved -Recurse -Force
}
