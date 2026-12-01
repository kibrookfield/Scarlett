#Requires -Version 5.1
param(
    [string]$LabPath='C:\TestBeds\VIctory-Discrete',
    [Parameter(Mandatory=$true)][string]$Candidate,
    [Parameter(Mandatory=$true)][string]$CandidateSha256,
    [Parameter(Mandatory=$true)][string]$ObserverDll,
    [Parameter(Mandatory=$true)][string]$LaunchSpecPath,
    [Parameter(Mandatory=$true)][string]$ResultPath,
    [string]$Holder='VIctory-Discrete/memory-instrumentation'
)

# Invoke only through the bed service while holding the lane's own lease.
# The existing scene helper owns input, its watcher and the exact game child.
$ErrorActionPreference='Stop'
$lab=[IO.Path]::GetFullPath($LabPath).TrimEnd('\')
$exe=Join-Path $lab 'victory.exe'
$pdb=Join-Path $lab 'victory.pdb'
$baseline='F736127BBFD062BDA3E413EA5CA0F50743D0D393BDE74E3E4FD944093C834ABD'
$scope=Split-Path -Parent ([IO.Path]::GetFullPath($ResultPath))
if(-not $scope.StartsWith($lab+'\memory-instrumentation\',[StringComparison]::OrdinalIgnoreCase)) {
    throw 'Result/backup scope must be inside the owned instrumentation lab directory'
}
$null=New-Item -ItemType Directory -Force -Path $scope
$backup=Join-Path $scope 'baseline-victory.exe'
if(Test-Path -LiteralPath $backup) { throw 'Use a fresh world trial scope' }
$result=[ordered]@{started_utc=[DateTime]::UtcNow.ToString('o');candidate=$Candidate
    candidate_sha256=$CandidateSha256;baseline_sha256=$baseline;root_restored=$false
    pdb_before=$null;pdb_after=$null;helper_exit=$null;passed=$false;error=$null}
$staged=$false
try {
    if(@(Get-Process -Name victory -ErrorAction SilentlyContinue).Count) {
        throw 'An existing game prevents root runner staging'
    }
    if((Get-FileHash -LiteralPath $exe).Hash -ne $baseline) { throw 'Unexpected lab root runner; preserve its owner' }
    if((Get-FileHash -LiteralPath $Candidate).Hash -ne $CandidateSha256) { throw 'Candidate hash mismatch' }
    if(Test-Path -LiteralPath $pdb) { $result.pdb_before=(Get-FileHash -LiteralPath $pdb).Hash }
    Copy-Item -LiteralPath $exe -Destination $backup
    if((Get-FileHash -LiteralPath $backup).Hash -ne $baseline) { throw 'Baseline backup hash mismatch' }
    $incoming=Join-Path $scope 'candidate-stage.exe'
    Copy-Item -LiteralPath $Candidate -Destination $incoming
    if((Get-FileHash -LiteralPath $incoming).Hash -ne $CandidateSha256) { throw 'Candidate staging copy hash mismatch' }
    [IO.File]::Replace($incoming,$exe,[NullString]::Value)
    $staged=$true
    if((Get-FileHash -LiteralPath $exe).Hash -ne $CandidateSha256) { throw 'Staged runner hash mismatch' }
    $global:LASTEXITCODE=0
    & (Join-Path $lab 'start-eye-trial.ps1') -ObserverMode On -EnterScene -LabPath $lab `
        -LaunchSpecPath $LaunchSpecPath -TemplatePath (Join-Path $lab 'menu-template.json') `
        -Holder $Holder -ExpectedExeSha256 $CandidateSha256 -ObserverDll $ObserverDll `
        -DurationSeconds 95 -MenuTimeoutSeconds 45
    $result.helper_exit=$LASTEXITCODE
    if($LASTEXITCODE -ne 0) { throw "Scene helper exited $LASTEXITCODE" }
    $result.passed=$true
} catch {
    $result.error=$_.Exception.Message
} finally {
    try {
        if($staged) {
            if(@(Get-Process -Name victory -ErrorAction SilentlyContinue).Count) {
                throw 'Scene helper left a game; active image must be reconciled before restoration'
            }
            $current=(Get-FileHash -LiteralPath $exe).Hash
            if($current -ne $CandidateSha256 -and $current -ne $baseline) {
                throw 'Lab runner changed outside this trial; preserve that change'
            }
            if($current -ne $baseline) {
                $restore=Join-Path $scope 'baseline-restore.exe'
                Copy-Item -LiteralPath $backup -Destination $restore
                if((Get-FileHash -LiteralPath $restore).Hash -ne $baseline) { throw 'Restoration copy hash mismatch' }
                [IO.File]::Replace($restore,$exe,[NullString]::Value)
            }
            if((Get-FileHash -LiteralPath $exe).Hash -ne $baseline) { throw 'Root runner restoration hash mismatch' }
            $result.root_restored=$true
        }
        if(Test-Path -LiteralPath $pdb) { $result.pdb_after=(Get-FileHash -LiteralPath $pdb).Hash }
        if($staged -and $result.pdb_before -ne $result.pdb_after) { throw 'Unmodified root PDB changed during trial' }
    } catch {
        $result.passed=$false
        $result.error=$_.Exception.Message
    }
    $result.completed_utc=[DateTime]::UtcNow.ToString('o')
    $result.staged=$staged
    [IO.File]::WriteAllText($ResultPath,($result|ConvertTo-Json -Depth 4))
}
$result|ConvertTo-Json -Depth 4
if(-not $result.passed) { exit 1 }
