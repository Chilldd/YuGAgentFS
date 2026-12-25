$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$fullBase = "R:\refs-poc\suppl\full-base"
$fullLw   = "R:\refs-poc\suppl\full-lw"
$refsCloneExe = "R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe"
$resultsDir = "R:\refs-poc\results"
$vhdxPath = "D:\Temp\refs-poc-devdrive.vhdx"

$env:CARGO_TARGET_DIR = $null
$env:RUSTC_WRAPPER = $null

function Get-Space([int]$waitSec = 3) {
    Start-Sleep -Seconds $waitSec
    $r = (Get-Volume -DriveLetter R).SizeRemaining
    $d = (Get-Volume -DriveLetter D).SizeRemaining
    $v = (Get-Item $vhdxPath).Length
    $os = Get-CimInstance Win32_OperatingSystem
    $usedMemGB = [math]::Round(($os.TotalVisibleMemorySize - $os.FreePhysicalMemory) / 1MB, 2)
    [PSCustomObject]@{
        RFreeMB   = [math]::Round($r / 1MB, 2)
        DFreeGB   = [math]::Round($d / 1GB, 2)
        VhdxMB    = [math]::Round($v / 1MB, 2)
        UsedMemGB = $usedMemGB
    }
}

function Invoke-NshBuild {
    param([string]$WorkDir, [string]$Label)
    Write-Host "`n--- [$Label] node scripts/nsh.mjs build in $WorkDir ---"
    $before = Get-Space 3
    $logOut = "R:\refs-poc\suppl\nsh_$Label.stdout.log"
    $logErr = "R:\refs-poc\suppl\nsh_$Label.stderr.log"
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $proc = Start-Process -FilePath "node" -ArgumentList @("scripts/nsh.mjs", "build") -WorkingDirectory $WorkDir -NoNewWindow -PassThru -RedirectStandardOutput $logOut -RedirectStandardError $logErr
    $peakMem = $before.UsedMemGB
    while (-not $proc.HasExited) {
        Start-Sleep -Milliseconds 1000
        $os = Get-CimInstance Win32_OperatingSystem
        $cm = [math]::Round(($os.TotalVisibleMemorySize - $os.FreePhysicalMemory) / 1MB, 2)
        if ($cm -gt $peakMem) { $peakMem = $cm }
    }
    $sw.Stop()
    $exit = $proc.ExitCode
    $after = Get-Space 3
    $allLines = @()
    if (Test-Path $logOut) { $allLines += @(Get-Content $logOut -ErrorAction SilentlyContinue) }
    if (Test-Path $logErr) { $allLines += @(Get-Content $logErr -ErrorAction SilentlyContinue) }
    $compiling = @($allLines | Where-Object { $_ -match 'Compiling\s+' })
    $rec = [ordered]@{
        label              = $Label
        exit_code          = $exit
        elapsed_s          = [math]::Round($sw.Elapsed.TotalSeconds, 2)
        compiling_crates   = $compiling.Count
        compiling_sample   = @($compiling | Select-Object -First 12 | ForEach-Object { $_.Trim() })
        r_disk_delta_mb    = [math]::Round($before.RFreeMB - $after.RFreeMB, 2)
        vhdx_delta_mb      = [math]::Round($after.VhdxMB - $before.VhdxMB, 2)
        r_free_after_gb    = [math]::Round($after.RFreeMB / 1024, 2)
        d_free_after_gb    = $after.DFreeGB
        peak_system_mem_gb = $peakMem
        tail_lines         = @($allLines | Select-Object -Last 8 | ForEach-Object { $_.Trim() })
    }
    Write-Host ("  exit={0} | time={1}s | compiling={2} | R: delta={3} MB | peakMem={4} GB | R: free={5} GB" -f $exit, $rec.elapsed_s, $rec.compiling_crates, $rec.r_disk_delta_mb, $peakMem, $rec.r_free_after_gb)
    return $rec
}

$res = [ordered]@{ steps = [ordered]@{} }

# 1. Warm up / verify build in full-base
$res.steps["base_first_build"] = Invoke-NshBuild -WorkDir $fullBase -Label "base_first_build"
if ($res.steps["base_first_build"].exit_code -ne 0) {
    $res | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\suppl1-nsh-full-build.json" -Encoding UTF8
    throw "base_first_build failed!"
}
$res.steps["base_noop_rebuild"] = Invoke-NshBuild -WorkDir $fullBase -Label "base_noop_rebuild"

# 2. Create Lightweight Worktree using production pattern: git worktree add + whitelist block clone
Write-Host "`n=== Creating Full Lightweight Worktree (git worktree add + whitelist block clone) ==="
if (Test-Path $fullLw) { git -C $fullBase worktree remove --force $fullLw 2>$null | Out-Null }
$commit = (git -C $fullBase rev-parse HEAD).Trim()

$sp0 = Get-Space 3
$swCreate = [System.Diagnostics.Stopwatch]::StartNew()
git -C $fullBase worktree add --quiet --detach $fullLw $commit
$whitelist = @(".nsh", "target", "ext\yug-git-native\target", "native\core\target")
$cloneDetails = [ordered]@{}
foreach ($rel in $whitelist) {
    $s = Join-Path $fullBase $rel
    $d = Join-Path $fullLw $rel
    if (Test-Path $s) {
        $st = (& $refsCloneExe $s $d --threads 16) | ConvertFrom-Json
        $cloneDetails[$rel] = [ordered]@{
            files = $st.total_files
            cloned = $st.cloned_files
            fallback = $st.fallback_files
            logical_gb = [math]::Round($st.logical_bytes / 1GB, 2)
            elapsed_ms = $st.elapsed_ms
        }
    }
}
$swCreate.Stop()
$sp1 = Get-Space 4

$res.steps["lw_create"] = [ordered]@{
    total_ms        = [math]::Round($swCreate.Elapsed.TotalMilliseconds, 2)
    r_disk_delta_mb = [math]::Round($sp0.RFreeMB - $sp1.RFreeMB, 2)
    vhdx_delta_mb   = [math]::Round($sp1.VhdxMB - $sp0.VhdxMB, 2)
    whitelist_stats = $cloneDetails
}
Write-Host ("Full LW created in {0:N0} ms | R: delta=+{1:N2} MB" -f $res.steps["lw_create"].total_ms, $res.steps["lw_create"].r_disk_delta_mb)

# 3. Full LW builds: first build, no-op rebuild, TSX incremental, Rust incremental
$res.steps["lw_first_build"] = Invoke-NshBuild -WorkDir $fullLw -Label "lw_first_build"
$res.steps["lw_noop_rebuild"] = Invoke-NshBuild -WorkDir $fullLw -Label "lw_noop_rebuild"

Add-Content "$fullLw\App.tsx" "`n// poc tsx incremental edit"
$res.steps["lw_tsx_incremental"] = Invoke-NshBuild -WorkDir $fullLw -Label "lw_tsx_incremental"

Add-Content "$fullLw\native\core\src\lib.rs" "`n// poc rust incremental edit"
$res.steps["lw_rust_incremental"] = Invoke-NshBuild -WorkDir $fullLw -Label "lw_rust_incremental"

# Clean up full-lw to free R: space for subsequent experiments
git -C $fullBase worktree remove --force $fullLw 2>$null | Out-Null
git -C $fullBase worktree prune 2>$null | Out-Null

$res | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\suppl1-nsh-full-build.json" -Encoding UTF8
Write-Host "`n=== Suppl 1 Complete ==="
