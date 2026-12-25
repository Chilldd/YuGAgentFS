$ErrorActionPreference = "Stop"

$p5Root = "R:\refs-poc\phase5-official"
$origRepo = "D:\WorkSpace\YuG\nsh\yug-git"
$refsCloneExe = "R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe"
$resultsDir = "R:\refs-poc\results"
$vhdxPath = "D:\Temp\refs-poc-devdrive.vhdx"

$env:CARGO_TARGET_DIR = $null
$env:RUSTC_WRAPPER = $null

if (Test-Path $p5Root) { Remove-Item $p5Root -Recurse -Force }
New-Item -ItemType Directory -Path $p5Root -Force | Out-Null

function Get-Space {
    Start-Sleep -Seconds 3
    $r = (Get-Volume -DriveLetter R).SizeRemaining
    $d = (Get-Volume -DriveLetter D).SizeRemaining
    $v = (Get-Item $vhdxPath).Length
    $os = Get-CimInstance Win32_OperatingSystem
    $usedMemGB = [math]::Round(($os.TotalVisibleMemorySize - $os.FreePhysicalMemory) / 1MB, 2)
    return [PSCustomObject]@{
        RFreeMB   = [math]::Round($r / 1MB, 2)
        DFreeGB   = [math]::Round($d / 1GB, 2)
        VhdxMB    = [math]::Round($v / 1MB, 2)
        UsedMemGB = $usedMemGB
    }
}

function Invoke-CargoBuild {
    param(
        [string]$WorkDir,
        [string]$Label,
        [string]$RustcWrapper = $null
    )
    Write-Host "`n--- [$Label] official cargo build in $WorkDir ---"
    $before = Get-Space
    $prevWrapper = $env:RUSTC_WRAPPER
    if ($RustcWrapper) { $env:RUSTC_WRAPPER = $RustcWrapper } else { $env:RUSTC_WRAPPER = $null }

    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $outFile = Join-Path $p5Root ("build_" + ($Label -replace '[^a-zA-Z0-9_-]','_') + ".log")
    $proc = Start-Process -FilePath $officialCargo -ArgumentList @("build", "--locked", "--manifest-path", (Join-Path $WorkDir "ext\yug-git-native\Cargo.toml")) -WorkingDirectory $WorkDir -NoNewWindow -PassThru -RedirectStandardError $outFile -RedirectStandardOutput "$outFile.stdout"

    $peakMemGB = $before.UsedMemGB
    while (-not $proc.HasExited) {
        Start-Sleep -Milliseconds 1000
        $os = Get-CimInstance Win32_OperatingSystem
        $curMem = [math]::Round(($os.TotalVisibleMemorySize - $os.FreePhysicalMemory) / 1MB, 2)
        if ($curMem -gt $peakMemGB) { $peakMemGB = $curMem }
    }
    $sw.Stop()
    $exitCode = $proc.ExitCode
    $env:RUSTC_WRAPPER = $prevWrapper

    $after = Get-Space
    $logLines = @(Get-Content $outFile -ErrorAction SilentlyContinue)
    $compilingLines = @($logLines | Where-Object { $_ -match '^\s*Compiling\s+' })
    $targetPath = Join-Path $WorkDir "ext\yug-git-native\target"
    $targetFiles = 0; $targetLogicalMB = 0
    if (Test-Path $targetPath) {
        $tf = @(Get-ChildItem $targetPath -Recurse -File -ErrorAction SilentlyContinue)
        $targetFiles = $tf.Count
        $targetLogicalMB = [math]::Round((($tf | Measure-Object Length -Sum).Sum) / 1MB, 2)
    }

    $rec = [ordered]@{
        label               = $Label
        exit_code           = $exitCode
        elapsed_s           = [math]::Round($sw.Elapsed.TotalSeconds, 2)
        compiling_crates    = $compilingLines.Count
        compiling_sample    = @($compilingLines | Select-Object -First 10 | ForEach-Object { $_.Trim() })
        r_disk_delta_mb     = [math]::Round($before.RFreeMB - $after.RFreeMB, 2)
        vhdx_delta_mb       = [math]::Round($after.VhdxMB - $before.VhdxMB, 2)
        r_free_after_gb     = [math]::Round($after.RFreeMB / 1024, 2)
        d_free_after_gb     = $after.DFreeGB
        peak_system_mem_gb  = $peakMemGB
        target_files        = $targetFiles
        target_logical_mb   = $targetLogicalMB
    }
    Write-Host ("  exit={0} | time={1}s | compiled={2} crates | R: delta={3} MB | target logical={4} MB ({5} files) | peakMem={6} GB | D: free={7} GB" -f $exitCode, $rec.elapsed_s, $rec.compiling_crates, $rec.r_disk_delta_mb, $targetLogicalMB, $targetFiles, $peakMemGB, $after.DFreeGB)
    if ($exitCode -ne 0) {
        Write-Host ($logLines | Select-Object -Last 20 | Out-String)
        throw "Build failed for $Label (exit=$exitCode)"
    }
    return $rec
}

$commit = (git -C $origRepo rev-parse HEAD).Trim()
$repoBase = "$p5Root\repo-base"
$wtStd    = "$p5Root\wt-standard"
$wsCopy   = "$p5Root\ws-normal-copy"
$wtLw     = "$p5Root\wt-lightweight"

Write-Host "=== Phase 5 (Official Cargo): Preparing Base Repo at $commit ==="
git clone --quiet $origRepo $repoBase
git -C $repoBase checkout --quiet $commit
git -C $repoBase config user.name "PoC"
git -C $repoBase config user.email "poc@local"

Push-Location $repoBase
$officialCargo = (rustup which cargo).Trim()
$officialRustc = (rustup which rustc).Trim()
Pop-Location
$env:RUSTC = $officialRustc
Write-Host ("Using project toolchain Cargo: {0} ({1})" -f $officialCargo, (& $officialCargo --version))

$res = [ordered]@{
    commit = $commit
    cargo_bin = $officialCargo
    cargo_version = (& $officialCargo --version).Trim()
    build_cmd = "cargo build --locked --manifest-path ext/yug-git-native/Cargo.toml"
    steps = [ordered]@{}
}

# 1. Group A: Base first build & no-op rebuild
$res.steps["A1_base_first_build"] = Invoke-CargoBuild -WorkDir $repoBase -Label "A1_base_first_build"
$res.steps["A2_base_noop_rebuild"] = Invoke-CargoBuild -WorkDir $repoBase -Label "A2_base_noop_rebuild"

# 2. Group B: Standard Worktree (no target inherited)
Write-Host "`n=== Creating Group B: Standard Worktree ==="
$spB0 = Get-Space
$swB = [System.Diagnostics.Stopwatch]::StartNew()
git -C $repoBase worktree add --quiet --detach $wtStd $commit
$swB.Stop()
$spB1 = Get-Space
$res.steps["B0_std_wt_create"] = [ordered]@{
    elapsed_ms = [math]::Round($swB.Elapsed.TotalMilliseconds, 2)
    r_disk_delta_mb = [math]::Round($spB0.RFreeMB - $spB1.RFreeMB, 2)
}
$res.steps["B1_std_wt_first_build"] = Invoke-CargoBuild -WorkDir $wtStd -Label "B1_std_wt_first_build"

# 3. Group C: Normal Full Copy (with target via robocopy /MT:8)
Write-Host "`n=== Creating Group C: Normal Copy Workspace (with target) ==="
$spC0 = Get-Space
$swC = [System.Diagnostics.Stopwatch]::StartNew()
$null = & robocopy $repoBase $wsCopy /E /R:0 /W:0 /XJ /MT:8 /NFL /NDL /NJH /NJS /NC /NS /NP
$swC.Stop()
$spC1 = Get-Space
$res.steps["C0_normal_copy_create"] = [ordered]@{
    elapsed_ms = [math]::Round($swC.Elapsed.TotalMilliseconds, 2)
    r_disk_delta_mb = [math]::Round($spC0.RFreeMB - $spC1.RFreeMB, 2)
    vhdx_delta_mb = [math]::Round($spC1.VhdxMB - $spC0.VhdxMB, 2)
}
Write-Host ("  Normal copy create: {0} ms | R: delta={1} MB" -f $res.steps["C0_normal_copy_create"].elapsed_ms, $res.steps["C0_normal_copy_create"].r_disk_delta_mb)
$res.steps["C1_normal_copy_first_build"] = Invoke-CargoBuild -WorkDir $wsCopy -Label "C1_normal_copy_first_build"

# 4. Group D: Lightweight Worktree (ReFS Block Cloning)
Write-Host "`n=== Creating Group D: Lightweight Worktree (ReFS Block Cloning) ==="
$spD0 = Get-Space
$swD = [System.Diagnostics.Stopwatch]::StartNew()
git -C $repoBase worktree add --quiet --no-checkout --detach $wtLw $commit
$lwCloneStats = (& $refsCloneExe $repoBase $wtLw --threads 8 --exclude .git) | ConvertFrom-Json
git -C $wtLw read-tree HEAD
$swD.Stop()
$spD1 = Get-Space
$res.steps["D0_lw_wt_create"] = [ordered]@{
    elapsed_ms = [math]::Round($swD.Elapsed.TotalMilliseconds, 2)
    r_disk_delta_mb = [math]::Round($spD0.RFreeMB - $spD1.RFreeMB, 2)
    vhdx_delta_mb = [math]::Round($spD1.VhdxMB - $spD0.VhdxMB, 2)
    clone_stats = $lwCloneStats
}
Write-Host ("  LW create: {0} ms | R: delta={1} MB | cloned={2}, fallback={3}" -f $res.steps["D0_lw_wt_create"].elapsed_ms, $res.steps["D0_lw_wt_create"].r_disk_delta_mb, $lwCloneStats.cloned_files, $lwCloneStats.fallback_files)
$res.steps["D1_lw_wt_first_build"] = Invoke-CargoBuild -WorkDir $wtLw -Label "D1_lw_wt_first_build"
$res.steps["D2_lw_wt_noop_rebuild"] = Invoke-CargoBuild -WorkDir $wtLw -Label "D2_lw_wt_noop_rebuild"

# Incremental build comparison: Group D vs Group B
Add-Content "$wtLw\native\core\src\lib.rs" "`n// poc incremental edit lw"
$res.steps["D3_lw_wt_incremental_build"] = Invoke-CargoBuild -WorkDir $wtLw -Label "D3_lw_wt_incremental_build"

Add-Content "$wtStd\native\core\src\lib.rs" "`n// poc incremental edit std"
$res.steps["B2_std_wt_incremental_build"] = Invoke-CargoBuild -WorkDir $wtStd -Label "B2_std_wt_incremental_build"

# 5. Parallel builds: 3 Lightweight Worktrees (create -> 2 parallel -> 3 parallel)
Write-Host "`n=== Creating 3 Parallel Lightweight Worktrees ==="
$pNames = @("wt-lw-p1", "wt-lw-p2", "wt-lw-p3")
$spPCreate0 = Get-Space
$pCreateTimes = @()
foreach ($pn in $pNames) {
    $wp = Join-Path $p5Root $pn
    $swP = [System.Diagnostics.Stopwatch]::StartNew()
    git -C $repoBase worktree add --quiet --no-checkout --detach $wp $commit
    $null = & $refsCloneExe $repoBase $wp --threads 8 --exclude .git
    git -C $wp read-tree HEAD
    $swP.Stop()
    $pCreateTimes += [math]::Round($swP.Elapsed.TotalMilliseconds, 2)
    Add-Content "$wp\native\core\src\lib.rs" "`n// parallel edit for $pn"
}
$spPCreate1 = Get-Space
$res.steps["P0_three_lw_create"] = [ordered]@{
    per_workspace_ms = $pCreateTimes
    total_r_disk_delta_mb = [math]::Round($spPCreate0.RFreeMB - $spPCreate1.RFreeMB, 2)
    vhdx_delta_mb = [math]::Round($spPCreate1.VhdxMB - $spPCreate0.VhdxMB, 2)
}
Write-Host ("  3x LW create: {0} ms | total R: delta={1} MB" -f ($pCreateTimes -join ", "), $res.steps["P0_three_lw_create"].total_r_disk_delta_mb)

# Run 2 parallel builds (p1, p2)
Write-Host "`n--- Running 2 Parallel LW Builds (p1, p2) ---"
$spP2Before = Get-Space
$swP2 = [System.Diagnostics.Stopwatch]::StartNew()
$jobs2 = @("wt-lw-p1", "wt-lw-p2") | ForEach-Object {
    $wp = Join-Path $p5Root $_
    $nm = $_
    Start-Job -ScriptBlock {
        param($w, $n, $root, $cargoBin, $rustcBin)
        $env:CARGO_TARGET_DIR = $null
        $env:RUSTC_WRAPPER = $null
        $env:RUSTC = $rustcBin
        $s = [System.Diagnostics.Stopwatch]::StartNew()
        $log = Join-Path $root "par2_$n.log"
        $p = Start-Process -FilePath $cargoBin -ArgumentList @("build", "--locked", "--manifest-path", (Join-Path $w "ext\yug-git-native\Cargo.toml")) -WorkingDirectory $w -NoNewWindow -Wait -PassThru -RedirectStandardError $log -RedirectStandardOutput "$log.out"
        $s.Stop()
        $comp = (@(Get-Content $log -ErrorAction SilentlyContinue) | Where-Object { $_ -match '^\s*Compiling\s+' }).Count
        return [PSCustomObject]@{ name = $n; exit_code = $p.ExitCode; elapsed_s = [math]::Round($s.Elapsed.TotalSeconds, 2); compiling_crates = $comp }
    } -ArgumentList $wp, $nm, $p5Root, $officialCargo, $officialRustc
}
$peakMemP2 = $spP2Before.UsedMemGB
while (($jobs2 | Where-Object { $_.State -eq 'Running' }).Count -gt 0) {
    Start-Sleep -Milliseconds 1000
    $os = Get-CimInstance Win32_OperatingSystem
    $curMem = [math]::Round(($os.TotalVisibleMemorySize - $os.FreePhysicalMemory) / 1MB, 2)
    if ($curMem -gt $peakMemP2) { $peakMemP2 = $curMem }
}
$p2Out = $jobs2 | Receive-Job
$jobs2 | Remove-Job
$swP2.Stop()
$spP2After = Get-Space
$res.steps["P1_two_parallel_lw_builds"] = [ordered]@{
    wall_time_s        = [math]::Round($swP2.Elapsed.TotalSeconds, 2)
    r_disk_delta_mb    = [math]::Round($spP2Before.RFreeMB - $spP2After.RFreeMB, 2)
    peak_system_mem_gb = $peakMemP2
    d_free_after_gb    = $spP2After.DFreeGB
    jobs               = $p2Out
}
Write-Host ("  2-Parallel done in {0}s | R: delta={1} MB | peak mem={2} GB" -f $res.steps["P1_two_parallel_lw_builds"].wall_time_s, $res.steps["P1_two_parallel_lw_builds"].r_disk_delta_mb, $peakMemP2)

# Run 3 parallel builds (p1, p2, p3)
Add-Content "$p5Root\wt-lw-p1\native\core\src\lib.rs" "`n// parallel3 edit p1"
Add-Content "$p5Root\wt-lw-p2\native\core\src\lib.rs" "`n// parallel3 edit p2"

Write-Host "`n--- Running 3 Parallel LW Builds (p1, p2, p3) ---"
$spP3Before = Get-Space
$swP3 = [System.Diagnostics.Stopwatch]::StartNew()
$jobs3 = $pNames | ForEach-Object {
    $wp = Join-Path $p5Root $_
    $nm = $_
    Start-Job -ScriptBlock {
        param($w, $n, $root, $cargoBin, $rustcBin)
        $env:CARGO_TARGET_DIR = $null
        $env:RUSTC_WRAPPER = $null
        $env:RUSTC = $rustcBin
        $s = [System.Diagnostics.Stopwatch]::StartNew()
        $log = Join-Path $root "par3_$n.log"
        $p = Start-Process -FilePath $cargoBin -ArgumentList @("build", "--locked", "--manifest-path", (Join-Path $w "ext\yug-git-native\Cargo.toml")) -WorkingDirectory $w -NoNewWindow -Wait -PassThru -RedirectStandardError $log -RedirectStandardOutput "$log.out"
        $s.Stop()
        $comp = (@(Get-Content $log -ErrorAction SilentlyContinue) | Where-Object { $_ -match '^\s*Compiling\s+' }).Count
        return [PSCustomObject]@{ name = $n; exit_code = $p.ExitCode; elapsed_s = [math]::Round($s.Elapsed.TotalSeconds, 2); compiling_crates = $comp }
    } -ArgumentList $wp, $nm, $p5Root, $officialCargo, $officialRustc
}
$peakMemP3 = $spP3Before.UsedMemGB
while (($jobs3 | Where-Object { $_.State -eq 'Running' }).Count -gt 0) {
    Start-Sleep -Milliseconds 1000
    $os = Get-CimInstance Win32_OperatingSystem
    $curMem = [math]::Round(($os.TotalVisibleMemorySize - $os.FreePhysicalMemory) / 1MB, 2)
    if ($curMem -gt $peakMemP3) { $peakMemP3 = $curMem }
}
$p3Out = $jobs3 | Receive-Job
$jobs3 | Remove-Job
$swP3.Stop()
$spP3After = Get-Space
$res.steps["P2_three_parallel_lw_builds"] = [ordered]@{
    wall_time_s        = [math]::Round($swP3.Elapsed.TotalSeconds, 2)
    r_disk_delta_mb    = [math]::Round($spP3Before.RFreeMB - $spP3After.RFreeMB, 2)
    peak_system_mem_gb = $peakMemP3
    d_free_after_gb    = $spP3After.DFreeGB
    jobs               = $p3Out
}
Write-Host ("  3-Parallel done in {0}s | R: delta={1} MB | peak mem={2} GB" -f $res.steps["P2_three_parallel_lw_builds"].wall_time_s, $res.steps["P2_three_parallel_lw_builds"].r_disk_delta_mb, $peakMemP3)

$res | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\phase5-official-cargo.json" -Encoding UTF8
Write-Host "`n=== Phase 5 (Official Cargo) Complete! Saved to $resultsDir\phase5-official-cargo.json ==="
