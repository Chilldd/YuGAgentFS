$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$origRepo = "D:\WorkSpace\YuG\nsh\yug-git"
$fullBase = "R:\refs-poc\suppl\full-base"
$refsCloneExe = "R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe"
$resultsDir = "R:\refs-poc\results"
$vhdxPath = "D:\Temp\refs-poc-devdrive.vhdx"

function Get-Space([int]$waitSec = 3) {
    Start-Sleep -Seconds $waitSec
    $r = (Get-Volume -DriveLetter R).SizeRemaining
    $d = (Get-Volume -DriveLetter D).SizeRemaining
    $v = (Get-Item $vhdxPath).Length
    [PSCustomObject]@{
        RFreeMB = [math]::Round($r / 1MB, 2)
        DFreeGB = [math]::Round($d / 1GB, 2)
        VhdxMB  = [math]::Round($v / 1MB, 2)
    }
}

function Get-Median($arr) {
    $s = $arr | Sort-Object
    $n = $s.Count
    if ($n % 2 -eq 1) { return $s[[int](($n - 1) / 2)] }
    return ($s[$n/2 - 1] + $s[$n/2]) / 2.0
}

Write-Host "=== Suppl 5: Preparing Full 38GB Base in $fullBase ==="
if (Test-Path $fullBase) { Remove-Item $fullBase -Recurse -Force }
$commit = (git -C $origRepo rev-parse HEAD).Trim()
git clone --quiet $origRepo $fullBase
git -C $fullBase checkout --quiet $commit
git -C $fullBase config user.name "PoC"
git -C $fullBase config user.email "poc@local"

$seedSw = [System.Diagnostics.Stopwatch]::StartNew()
$cacheDirs = @(".nsh", "target", "ext\yug-git-native\target", "native\core\target")
foreach ($rel in $cacheDirs) {
    $srcD = Join-Path $origRepo $rel
    $dstD = Join-Path $fullBase $rel
    if (Test-Path $srcD) {
        Write-Host "  Seeding $rel from original repo (read-only)..."
        $null = & robocopy $srcD $dstD /E /R:0 /W:0 /XJ /MT:16 /NFL /NDL /NJH /NJS /NC /NS /NP
    }
}
$seedSw.Stop()
$spAfterSeed = Get-Space 4
Write-Host ("Seeded full 38GB base in {0:N1}s | R: free={1:N2} GB | D: free={2:N2} GB | VHDX={3:N2} GB" -f $seedSw.Elapsed.TotalSeconds, ($spAfterSeed.RFreeMB/1024), $spAfterSeed.DFreeGB, ($spAfterSeed.VhdxMB/1024))

# Benchmark 3 runs with --threads 8, plus 1 run with --threads 16
$runsT8 = @()
for ($i = 1; $i -le 3; $i++) {
    $dst = "R:\refs-poc\suppl\full-clone-t8-run$i"
    if (Test-Path $dst) { Remove-Item $dst -Recurse -Force }
    $sp0 = Get-Space 3
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $jsonStr = & $refsCloneExe $fullBase $dst --threads 8 --exclude .git
    $sw.Stop()
    $stats = $jsonStr | ConvertFrom-Json
    $sp1 = Get-Space 4

    # Measure delete time
    $delSw = [System.Diagnostics.Stopwatch]::StartNew()
    Remove-Item $dst -Recurse -Force
    $delSw.Stop()
    $sp2 = Get-Space 4

    $rec = [ordered]@{
        run                = $i
        threads            = 8
        total_files        = $stats.total_files
        dirs               = $stats.dirs
        cloned_files       = $stats.cloned_files
        empty_files        = $stats.empty_files
        fallback_files     = $stats.fallback_files
        failed_files       = $stats.failed_files
        skipped_reparse    = $stats.skipped_reparse
        logical_gb         = [math]::Round($stats.logical_bytes / 1GB, 2)
        clone_elapsed_ms   = [math]::Round($sw.Elapsed.TotalMilliseconds, 2)
        r_metadata_delta_mb = [math]::Round($sp0.RFreeMB - $sp1.RFreeMB, 2)
        vhdx_delta_mb      = [math]::Round($sp1.VhdxMB - $sp0.VhdxMB, 2)
        delete_elapsed_ms  = [math]::Round($delSw.Elapsed.TotalMilliseconds, 2)
        r_reclaimed_mb     = [math]::Round($sp2.RFreeMB - $sp1.RFreeMB, 2)
        r_free_after_gb    = [math]::Round($sp2.RFreeMB / 1024, 2)
        d_free_after_gb    = $sp2.DFreeGB
    }
    $runsT8 += $rec
    Write-Host ("  Run {0} (8T): {1:N0} files ({2:N2} GB) cloned in {3:N0} ms | R: delta=+{4:N2} MB | del={5:N0} ms | reclaimed={6:N2} MB" -f $i, $rec.total_files, $rec.logical_gb, $rec.clone_elapsed_ms, $rec.r_metadata_delta_mb, $rec.delete_elapsed_ms, $rec.r_reclaimed_mb)
}

# 1 run with 16 threads
$dst16 = "R:\refs-poc\suppl\full-clone-t16"
if (Test-Path $dst16) { Remove-Item $dst16 -Recurse -Force }
$sp0 = Get-Space 3
$sw16 = [System.Diagnostics.Stopwatch]::StartNew()
$stats16 = (& $refsCloneExe $fullBase $dst16 --threads 16 --exclude .git) | ConvertFrom-Json
$sw16.Stop()
$sp1 = Get-Space 4
Remove-Item $dst16 -Recurse -Force
$sp2 = Get-Space 3

$runT16 = [ordered]@{
    threads             = 16
    total_files         = $stats16.total_files
    logical_gb          = [math]::Round($stats16.logical_bytes / 1GB, 2)
    clone_elapsed_ms    = [math]::Round($sw16.Elapsed.TotalMilliseconds, 2)
    r_metadata_delta_mb = [math]::Round($sp0.RFreeMB - $sp1.RFreeMB, 2)
    fallback_files      = $stats16.fallback_files
    failed_files        = $stats16.failed_files
}
Write-Host ("  Run (16T): {0:N0} files ({1:N2} GB) cloned in {2:N0} ms | R: delta=+{3:N2} MB" -f $runT16.total_files, $runT16.logical_gb, $runT16.clone_elapsed_ms, $runT16.r_metadata_delta_mb)

$out = [ordered]@{
    seed_elapsed_s      = [math]::Round($seedSw.Elapsed.TotalSeconds, 2)
    median_clone_t8_ms  = [math]::Round((Get-Median ($runsT8 | ForEach-Object { $_.clone_elapsed_ms })), 2)
    median_meta_t8_mb   = [math]::Round((Get-Median ($runsT8 | ForEach-Object { $_.r_metadata_delta_mb })), 2)
    median_delete_t8_ms = [math]::Round((Get-Median ($runsT8 | ForEach-Object { $_.delete_elapsed_ms })), 2)
    runs_t8             = $runsT8
    run_t16             = $runT16
}
$out | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\suppl5-full-38gb-clone.json" -Encoding UTF8
Write-Host "=== Suppl 5 Complete ==="
