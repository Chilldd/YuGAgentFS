$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$p6Root = "R:\refs-poc\phase6"
$baseRepo = "R:\refs-poc\phase5-official\repo-base"
$refsCloneExe = "R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe"
$resultsDir = "R:\refs-poc\results"

# Pre-clean any previous phase6 worktrees
foreach ($d in @("ws-agent-a","ws-agent-b","ws-agent-c","ws-agent-crash")) {
    $wp = Join-Path $p6Root $d
    if (Test-Path $wp) { git -C $baseRepo worktree remove --force $wp 2>$null | Out-Null }
}
git -C $baseRepo worktree prune 2>$null | Out-Null

Push-Location $baseRepo
$officialCargo = (rustup which cargo).Trim()
$officialRustc = (rustup which rustc).Trim()
$baseCommit = (git rev-parse HEAD).Trim()
Pop-Location

if (Test-Path $p6Root) { Remove-Item $p6Root -Recurse -Force }
New-Item -ItemType Directory -Path $p6Root -Force | Out-Null

function Get-RFreeMB([int]$waitSec = 3) {
    Start-Sleep -Seconds $waitSec
    return [math]::Round((Get-Volume -DriveLetter R).SizeRemaining / 1MB, 2)
}

$freeStartMB = Get-RFreeMB 3
Write-Host ("=== Phase 6: 3-Agent Concurrent Simulation (Base=$baseCommit, R: free={0} MB) ===" -f $freeStartMB)

# Create 3 Lightweight Workspaces for Agent A, B, C
$agents = @(
    @{ name = "agent-a"; branch = "agent/feature-a"; ws = "$p6Root\ws-agent-a" },
    @{ name = "agent-b"; branch = "agent/feature-b"; ws = "$p6Root\ws-agent-b" },
    @{ name = "agent-c"; branch = "agent/feature-c"; ws = "$p6Root\ws-agent-c" }
)

$createSw = [System.Diagnostics.Stopwatch]::StartNew()
foreach ($ag in $agents) {
    # Clean any stale branch name
    git -C $baseRepo branch -D $ag.branch 2>$null | Out-Null
    git -C $baseRepo worktree add --quiet --no-checkout -b $ag.branch $ag.ws $baseCommit
    $null = & $refsCloneExe $baseRepo $ag.ws --threads 8 --exclude .git
    git -C $ag.ws read-tree HEAD
}
$createSw.Stop()
$freeAfterCreateMB = Get-RFreeMB 3
Write-Host ("Created 3 agent workspaces in {0:N1} ms | R: delta = {1:N2} MB" -f $createSw.Elapsed.TotalMilliseconds, ($freeStartMB - $freeAfterCreateMB))

# Launch 3 independent agent processes concurrently
# Agent A: modifies ext/yug-git-native/src/lib.rs (adds comment/const), builds, commits
# Agent B: modifies native/core/src/lib.rs (adds comment/fn), builds, commits
# Agent C: intentionally introduces syntax error -> build fails -> recovers by fixing -> builds -> commits
$simSw = [System.Diagnostics.Stopwatch]::StartNew()

$jobA = Start-Job -ScriptBlock {
    param($ws, $cargoBin, $rustcBin)
    $env:CARGO_TARGET_DIR = $null; $env:RUSTC_WRAPPER = $null; $env:RUSTC = $rustcBin
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    Add-Content "$ws\ext\yug-git-native\src\lib.rs" "`n#[allow(dead_code)] const AGENT_A_MARKER: &str = `"agent-a`";"
    $p = Start-Process -FilePath $cargoBin -ArgumentList @("build", "--locked", "--manifest-path", "$ws\ext\yug-git-native\Cargo.toml") -WorkingDirectory $ws -NoNewWindow -Wait -PassThru -RedirectStandardError "$ws\agent_a.log" -RedirectStandardOutput "$ws\agent_a.out"
    $exit = $p.ExitCode
    if ($exit -eq 0) {
        git -C $ws add ext/yug-git-native/src/lib.rs 2>$null
        git -C $ws commit -m "agent-a: add marker in yug-git-native" --quiet 2>$null
    }
    $sw.Stop()
    [PSCustomObject]@{
        agent = "agent-a"
        build_exit = $exit
        commit = (git -C $ws rev-parse HEAD).Trim()
        branch = (git -C $ws branch --show-current).Trim()
        elapsed_s = [math]::Round($sw.Elapsed.TotalSeconds, 2)
    }
} -ArgumentList $agents[0].ws, $officialCargo, $officialRustc

$jobB = Start-Job -ScriptBlock {
    param($ws, $cargoBin, $rustcBin)
    $env:CARGO_TARGET_DIR = $null; $env:RUSTC_WRAPPER = $null; $env:RUSTC = $rustcBin
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    Add-Content "$ws\native\core\src\lib.rs" "`n#[allow(dead_code)] pub fn agent_b_marker() -> &'static str { `"agent-b`" }"
    $p = Start-Process -FilePath $cargoBin -ArgumentList @("build", "--locked", "--manifest-path", "$ws\ext\yug-git-native\Cargo.toml") -WorkingDirectory $ws -NoNewWindow -Wait -PassThru -RedirectStandardError "$ws\agent_b.log" -RedirectStandardOutput "$ws\agent_b.out"
    $exit = $p.ExitCode
    if ($exit -eq 0) {
        git -C $ws add native/core/src/lib.rs 2>$null
        git -C $ws commit -m "agent-b: add marker in yug-git-core" --quiet 2>$null
    }
    $sw.Stop()
    [PSCustomObject]@{
        agent = "agent-b"
        build_exit = $exit
        commit = (git -C $ws rev-parse HEAD).Trim()
        branch = (git -C $ws branch --show-current).Trim()
        elapsed_s = [math]::Round($sw.Elapsed.TotalSeconds, 2)
    }
} -ArgumentList $agents[1].ws, $officialCargo, $officialRustc

$jobC = Start-Job -ScriptBlock {
    param($ws, $cargoBin, $rustcBin)
    $env:CARGO_TARGET_DIR = $null; $env:RUSTC_WRAPPER = $null; $env:RUSTC = $rustcBin
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $origContent = Get-Content "$ws\native\core\src\lib.rs" -Raw
    # Step 1: Introduce deliberate syntax error
    Set-Content "$ws\native\core\src\lib.rs" ($origContent + "`nfn broken_agent_c( { invalid syntax }") -NoNewline
    $pFail = Start-Process -FilePath $cargoBin -ArgumentList @("build", "--locked", "--manifest-path", "$ws\ext\yug-git-native\Cargo.toml") -WorkingDirectory $ws -NoNewWindow -Wait -PassThru -RedirectStandardError "$ws\agent_c_fail.log" -RedirectStandardOutput "$ws\agent_c_fail.out"
    $failExit = $pFail.ExitCode

    # Step 2: Recover by fixing the code
    Set-Content "$ws\native\core\src\lib.rs" ($origContent + "`n#[allow(dead_code)] pub fn agent_c_recovered() -> bool { true }") -NoNewline
    $pOk = Start-Process -FilePath $cargoBin -ArgumentList @("build", "--locked", "--manifest-path", "$ws\ext\yug-git-native\Cargo.toml") -WorkingDirectory $ws -NoNewWindow -Wait -PassThru -RedirectStandardError "$ws\agent_c_ok.log" -RedirectStandardOutput "$ws\agent_c_ok.out"
    $okExit = $pOk.ExitCode
    if ($okExit -eq 0) {
        git -C $ws add native/core/src/lib.rs 2>$null
        git -C $ws commit -m "agent-c: recover from build error and commit" --quiet 2>$null
    }
    $sw.Stop()
    [PSCustomObject]@{
        agent = "agent-c"
        first_fail_exit = $failExit
        recovered_build_exit = $okExit
        commit = (git -C $ws rev-parse HEAD).Trim()
        branch = (git -C $ws branch --show-current).Trim()
        elapsed_s = [math]::Round($sw.Elapsed.TotalSeconds, 2)
    }
} -ArgumentList $agents[2].ws, $officialCargo, $officialRustc

$allJobs = @($jobA, $jobB, $jobC)
$allJobs | Wait-Job | Out-Null
$agentResults = $allJobs | Receive-Job
$allJobs | Remove-Job
$simSw.Stop()

$freeAfterSimMB = Get-RFreeMB 3
Write-Host ("Concurrent 3-agent simulation finished in {0:N2}s | R: used since start = {1:N2} MB" -f $simSw.Elapsed.TotalSeconds, ($freeStartMB - $freeAfterSimMB))

# Verify isolation
$aContent = Get-Content "$($agents[0].ws)\native\core\src\lib.rs" -Raw
$bContent = Get-Content "$($agents[1].ws)\ext\yug-git-native\src\lib.rs" -Raw
$baseClean = [string]::IsNullOrWhiteSpace(((git -C $baseRepo status --porcelain) -join "`n"))
$commitsDistinct = ($agentResults[0].commit -ne $agentResults[1].commit) -and ($agentResults[1].commit -ne $agentResults[2].commit) -and ($agentResults[0].commit -ne $baseCommit)
$fileIsolationOk = (-not ($aContent -match "agent_b_marker")) -and (-not ($bContent -match "AGENT_A_MARKER")) -and $baseClean

# Test abnormal exit cleanup (create ws-crash, leave dirty untracked files, force remove + prune)
$wsCrash = "$p6Root\ws-agent-crash"
git -C $baseRepo worktree add --quiet --no-checkout --detach $wsCrash $baseCommit
$null = & $refsCloneExe $baseRepo $wsCrash --threads 8 --exclude .git
git -C $wsCrash read-tree HEAD
Set-Content "$wsCrash\orphan_dirty.tmp" "leftover from crashed agent"
# Simulate crash where directory is deleted externally or force-removed
git -C $baseRepo worktree remove --force $wsCrash
git -C $baseRepo worktree prune
$crashCleanupOk = (-not (Test-Path $wsCrash)) -and (-not (((git -C $baseRepo worktree list) -join "`n") -match "ws-agent-crash"))

# Test deleting Agent A does NOT break Agent B or Agent C
git -C $baseRepo worktree remove --force $agents[0].ws
$env:CARGO_TARGET_DIR = $null; $env:RUSTC_WRAPPER = $null; $env:RUSTC = $officialRustc
$pBCheck = Start-Process -FilePath $officialCargo -ArgumentList @("build", "--locked", "--manifest-path", "$($agents[1].ws)\ext\yug-git-native\Cargo.toml") -WorkingDirectory $agents[1].ws -NoNewWindow -Wait -PassThru
$pCCheck = Start-Process -FilePath $officialCargo -ArgumentList @("build", "--locked", "--manifest-path", "$($agents[2].ws)\ext\yug-git-native\Cargo.toml") -WorkingDirectory $agents[2].ws -NoNewWindow -Wait -PassThru
$deleteASurvivalOk = (-not (Test-Path $agents[0].ws)) -and ($pBCheck.ExitCode -eq 0) -and ($pCCheck.ExitCode -eq 0)

# Remove remaining Agent B and Agent C workspaces and check space reclamation
git -C $baseRepo worktree remove --force $agents[1].ws
git -C $baseRepo worktree remove --force $agents[2].ws
git -C $baseRepo worktree prune
foreach ($ag in $agents) { git -C $baseRepo branch -D $ag.branch 2>$null | Out-Null }

$freeAfterCleanupMB = Get-RFreeMB 6
$reclaimedMB = [math]::Round($freeAfterCleanupMB - $freeAfterSimMB, 2)
$netResidualMB = [math]::Round($freeStartMB - $freeAfterCleanupMB, 2)

$summary = [ordered]@{
    create_3_ws_ms          = [math]::Round($createSw.Elapsed.TotalMilliseconds, 2)
    create_3_ws_disk_mb     = [math]::Round($freeStartMB - $freeAfterCreateMB, 2)
    concurrent_wall_s       = [math]::Round($simSw.Elapsed.TotalSeconds, 2)
    total_disk_used_peak_mb = [math]::Round($freeStartMB - $freeAfterSimMB, 2)
    agents                  = $agentResults
    commits_distinct        = $commitsDistinct
    file_isolation_ok       = $fileIsolationOk
    base_repo_clean         = $baseClean
    crash_cleanup_ok        = $crashCleanupOk
    delete_a_b_c_intact     = $deleteASurvivalOk
    reclaimed_after_del_mb  = $reclaimedMB
    net_residual_mb         = $netResidualMB
}

$summary | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\phase6.json" -Encoding UTF8
Write-Host "`n=== Phase 6 Results ==="
$summary | ConvertTo-Json -Depth 6 | Write-Host
