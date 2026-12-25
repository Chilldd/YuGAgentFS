$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$origRepo = "D:\WorkSpace\YuG\nsh\yug-git"
$raceRoot = "R:\refs-poc\suppl\race"
$raceBase = "$raceRoot\race-base"
$refsCloneExe = "R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe"
$resultsDir = "R:\refs-poc\results"

if (Test-Path $raceRoot) { Remove-Item $raceRoot -Recurse -Force }
New-Item -ItemType Directory -Path $raceRoot -Force | Out-Null

$commit = (git -C $origRepo rev-parse HEAD).Trim()
git clone --quiet $origRepo $raceBase
git -C $raceBase checkout --quiet $commit

Push-Location $raceBase
$officialCargo = (rustup which cargo).Trim()
$officialRustc = (rustup which rustc).Trim()
Pop-Location
$env:CARGO_TARGET_DIR = $null; $env:RUSTC_WRAPPER = $null; $env:RUSTC = $officialRustc

Write-Host "=== Suppl 2: Starting 60s cold build in race-base, cloning mid-build ==="
$baseLog = "$raceRoot\base_build.log"
$baseProc = Start-Process -FilePath $officialCargo -ArgumentList @("build", "--locked", "--manifest-path", "$raceBase\ext\yug-git-native\Cargo.toml") -WorkingDirectory $raceBase -NoNewWindow -PassThru -RedirectStandardError $baseLog -RedirectStandardOutput "$baseLog.out"

function Test-CargoLockHeld([string]$lockFile) {
    if (-not (Test-Path $lockFile)) { return "not_found" }
    try {
        $fs = [System.IO.File]::Open($lockFile, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
        $fs.Dispose()
        return "unlocked"
    } catch {
        return "locked_by_cargo"
    }
}

$snapshots = @()
foreach ($delaySec in @(6, 18)) {
    $waitNow = if ($delaySec -eq 6) { 6 } else { 12 }
    Start-Sleep -Seconds $waitNow
    $tag = "t${delaySec}s"
    $wt = "$raceRoot\wt-$tag"
    $baseStillRunning = -not $baseProc.HasExited
    $lockState = Test-CargoLockHeld "$raceBase\ext\yug-git-native\target\.cargo-lock"
    $lockStateDebug = Test-CargoLockHeld "$raceBase\ext\yug-git-native\target\debug\.cargo-lock"

    Write-Host ("  [{0}] baseRunning={1} | lock={2} | debugLock={3} -> creating LW worktree..." -f $tag, $baseStillRunning, $lockState, $lockStateDebug)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    git -C $raceBase worktree add --quiet --detach $wt $commit
    $cloneOut = & $refsCloneExe "$raceBase\ext\yug-git-native\target" "$wt\ext\yug-git-native\target" --threads 8 2>&1
    $cloneExit = $LASTEXITCODE
    $sw.Stop()

    $cloneJson = $null
    try {
        $jsonLine = ($cloneOut | Where-Object { $_ -match '^\{' } | Select-Object -Last 1)
        if ($jsonLine) { $cloneJson = $jsonLine | ConvertFrom-Json }
    } catch {}

    $snapshots += [ordered]@{
        tag                 = $tag
        base_still_running  = $baseStillRunning
        cargo_lock_state    = $lockState
        debug_lock_state    = $lockStateDebug
        clone_exit_code     = $cloneExit
        clone_elapsed_ms    = [math]::Round($sw.Elapsed.TotalMilliseconds, 2)
        clone_stats         = $cloneJson
        clone_raw_stderr    = @($cloneOut | Where-Object { $_ -notmatch '^\{' } | Select-Object -First 10)
        wt_path             = $wt
    }
    Write-Host ("    cloneExit={0} | cloned={1} | fallback={2} | failed={3}" -f $cloneExit, $cloneJson.cloned_files, $cloneJson.fallback_files, $cloneJson.failed_files)
}

# Wait for base build to finish
$baseProc.WaitForExit()
Write-Host ("Base build exited with code={0}" -f $baseProc.ExitCode)

# Now verify whether each mid-build cloned worktree can build cleanly and whether cache is corrupted
$verifyResults = @()
foreach ($snap in $snapshots) {
    $wt = $snap.wt_path
    $tag = $snap.tag
    Write-Host "  Verifying cargo build in $wt..."
    $vLog = "$raceRoot\verify_$tag.log"
    $vSw = [System.Diagnostics.Stopwatch]::StartNew()
    $vp = Start-Process -FilePath $officialCargo -ArgumentList @("build", "--locked", "--manifest-path", "$wt\ext\yug-git-native\Cargo.toml") -WorkingDirectory $wt -NoNewWindow -Wait -PassThru -RedirectStandardError $vLog -RedirectStandardOutput "$vLog.out"
    $vSw.Stop()
    $lines = @(Get-Content $vLog -ErrorAction SilentlyContinue)
    $comp = @($lines | Where-Object { $_ -match '^\s*Compiling\s+' }).Count
    $errs = @($lines | Where-Object { $_ -match 'error\[|corrupt|invalid|failed' } | Select-Object -First 8)
    $verifyResults += [ordered]@{
        tag              = $tag
        build_exit_code  = $vp.ExitCode
        build_elapsed_s  = [math]::Round($vSw.Elapsed.TotalSeconds, 2)
        compiling_crates = $comp
        error_lines      = $errs
    }
    Write-Host ("    [{0}] verify build exit={1} | time={2}s | compiled={3} crates" -f $tag, $vp.ExitCode, [math]::Round($vSw.Elapsed.TotalSeconds, 2), $comp)
}

# Clean up worktrees (keep logs & json)
foreach ($snap in $snapshots) {
    git -C $raceBase worktree remove --force $snap.wt_path 2>$null | Out-Null
}
git -C $raceBase worktree prune 2>$null | Out-Null

$out = [ordered]@{
    base_build_exit_code = $baseProc.ExitCode
    mid_build_snapshots  = $snapshots
    post_clone_builds    = $verifyResults
}
$out | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\suppl2-concurrent-build.json" -Encoding UTF8
Write-Host "=== Suppl 2 Complete ==="
