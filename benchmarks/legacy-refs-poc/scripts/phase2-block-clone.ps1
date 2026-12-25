$ErrorActionPreference = "Stop"

$baseDir = "R:\refs-poc\base"
$normalDir = "R:\refs-poc\normal-copy"
$cowDir = "R:\refs-poc\cow-copy"
$resultsDir = "R:\refs-poc\results"
$refsCloneExe = "R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe"
$vhdxPath = "D:\Temp\refs-poc-devdrive.vhdx"

function Get-SpaceSnapshot {
    # Flush/settle briefly
    Start-Sleep -Milliseconds 1500
    $rVol = Get-Volume -DriveLetter R
    $dVol = Get-Volume -DriveLetter D
    $vhdxBytes = (Get-Item $vhdxPath).Length
    [PSCustomObject]@{
        RFreeBytes = [int64]$rVol.SizeRemaining
        DFreeBytes = [int64]$dVol.SizeRemaining
        VhdxBytes  = [int64]$vhdxBytes
    }
}

function Get-Median($arr) {
    $sorted = $arr | Sort-Object
    $n = $sorted.Count
    if ($n -eq 0) { return 0 }
    if ($n % 2 -eq 1) { return $sorted[[int](($n - 1) / 2)] }
    return ($sorted[$n / 2 - 1] + $sorted[$n / 2]) / 2.0
}

function Write-RandomFile([string]$path, [int64]$size, [int]$seed) {
    $rng = [System.Random]::new($seed)
    $fs = [System.IO.File]::Create($path)
    try {
        if ($size -eq 0) { return }
        $bufSize = [int][Math]::Min(4MB, $size)
        $buf = New-Object byte[] $bufSize
        [int64]$rem = $size
        while ($rem -gt 0) {
            $toWrite = [int][Math]::Min($bufSize, $rem)
            $rng.NextBytes($buf)
            $fs.Write($buf, 0, $toWrite)
            $rem -= $toWrite
        }
    } finally {
        $fs.Dispose()
    }
}

Write-Output "=== Phase 2: Generating Test Dataset in $baseDir ==="
if (Test-Path $baseDir) { Remove-Item $baseDir -Recurse -Force }
New-Item -ItemType Directory -Path $baseDir, "$baseDir\small_files", "$baseDir\medium_bins", "$baseDir\edge_cases" -Force | Out-Null

$genSw = [System.Diagnostics.Stopwatch]::StartNew()

# 1. 1 GiB large random file
Write-RandomFile "$baseDir\large_1gb.bin" (1GB) 1001

# 2. 2000 small files (20 dirs x 100 files, 128B..16384B)
$smallRng = [System.Random]::new(2002)
for ($d = 0; $d -lt 20; $d++) {
    $sub = "$baseDir\small_files\pkg_$($d.ToString('00'))"
    New-Item -ItemType Directory -Path $sub -Force | Out-Null
    for ($f = 0; $f -lt 100; $f++) {
        $sz = $smallRng.Next(128, 16385)
        $buf = New-Object byte[] $sz
        $smallRng.NextBytes($buf)
        [System.IO.File]::WriteAllBytes("$sub\file_$($f.ToString('000')).dat", $buf)
    }
}

# 3. 20 medium/large binary files (10MB..40MB, ~500MB total)
$medSizesMB = @(10,12,15,18,20,22,25,28,30,32,35,38,40,14,16,24,26,34,21,40)
for ($i = 0; $i -lt $medSizesMB.Count; $i++) {
    Write-RandomFile "$baseDir\medium_bins\artifact_$($i.ToString('00')).rlib" ($medSizesMB[$i] * 1MB) (3000 + $i)
}

# 4. Edge case files
Write-RandomFile "$baseDir\edge_cases\empty_0b.bin" 0 4000
Write-RandomFile "$baseDir\edge_cases\tiny_1b.bin" 1 4001
Write-RandomFile "$baseDir\edge_cases\unaligned_4095b.bin" 4095 4002
Write-RandomFile "$baseDir\edge_cases\aligned_4096b.bin" 4096 4003
Write-RandomFile "$baseDir\edge_cases\unaligned_4097b.bin" 4097 4004
Write-RandomFile "$baseDir\edge_cases\unaligned_123456b.bin" 123456 4005
Write-RandomFile "$baseDir\edge_cases\unaligned_5mb_plus_777.bin" (5MB + 777) 4006

$genSw.Stop()
$baseFiles = @(Get-ChildItem $baseDir -Recurse -File)
$baseLogicalBytes = ($baseFiles | Measure-Object -Property Length -Sum).Sum
Write-Output ("Dataset generated in {0:N2}s: {1} files, {2:N2} MB logical" -f $genSw.Elapsed.TotalSeconds, $baseFiles.Count, ($baseLogicalBytes / 1MB))

$results = [ordered]@{
    dataset = [ordered]@{
        total_files   = $baseFiles.Count
        logical_bytes = $baseLogicalBytes
        logical_mb    = [math]::Round($baseLogicalBytes / 1MB, 2)
    }
    robocopy_noclone_probe = $null
    benchmarks = [ordered]@{}
}

# Probe robocopy /NOCLONE on this Windows build
Write-Output "`n=== Probing robocopy /NOCLONE ==="
$probeDst = "$normalDir\noclone_probe"
if (Test-Path $probeDst) { Remove-Item $probeDst -Recurse -Force }
$probeOut = & robocopy "$baseDir\edge_cases" $probeDst /E /R:0 /W:0 /XJ /NOCLONE 2>&1
$probeExit = $LASTEXITCODE
$results.robocopy_noclone_probe = [ordered]@{
    exit_code = $probeExit
    output    = ($probeOut -join "`n").Trim()
}
Write-Output ("robocopy /NOCLONE exit_code={0}" -f $probeExit)
if (Test-Path $probeDst) { Remove-Item $probeDst -Recurse -Force }

function Run-Benchmark {
    param(
        [string]$Name,
        [string]$DestBase,
        [scriptblock]$Action,
        [int]$Runs = 3
    )
    Write-Output "`n=== Benchmark: $Name ($Runs runs) ==="
    $runRecords = @()
    for ($r = 1; $r -le $Runs; $r++) {
        $dst = Join-Path $DestBase ("run_" + $r)
        if (Test-Path $dst) { Remove-Item $dst -Recurse -Force }
        $before = Get-SpaceSnapshot
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $extra = & $Action $baseDir $dst
        $sw.Stop()
        $after = Get-SpaceSnapshot
        $deltaRUsedMB = [math]::Round(($before.RFreeBytes - $after.RFreeBytes) / 1MB, 2)
        $deltaVhdxMB  = [math]::Round(($after.VhdxBytes - $before.VhdxBytes) / 1MB, 2)
        $rec = [ordered]@{
            run               = $r
            elapsed_ms        = [math]::Round($sw.Elapsed.TotalMilliseconds, 2)
            r_used_delta_mb   = $deltaRUsedMB
            vhdx_delta_mb     = $deltaVhdxMB
            r_free_after_gb   = [math]::Round($after.RFreeBytes / 1GB, 2)
            d_free_after_gb   = [math]::Round($after.DFreeBytes / 1GB, 2)
            extra             = $extra
        }
        $runRecords += $rec
        Write-Output ("  Run {0}: {1:N1} ms | R: used +{2:N2} MB | VHDX +{3:N2} MB | R: free {4:N2} GB" -f $r, $rec.elapsed_ms, $deltaRUsedMB, $deltaVhdxMB, $rec.r_free_after_gb)
        # Clean up between runs except keep last run for verification if needed
        if ($r -lt $Runs) {
            Remove-Item $dst -Recurse -Force
        }
    }
    $medMs = [math]::Round((Get-Median ($runRecords | ForEach-Object { $_.elapsed_ms })), 2)
    $medR  = [math]::Round((Get-Median ($runRecords | ForEach-Object { $_.r_used_delta_mb })), 2)
    $medV  = [math]::Round((Get-Median ($runRecords | ForEach-Object { $_.vhdx_delta_mb })), 2)
    Write-Output ("  MEDIAN: {0:N1} ms | R: used +{1:N2} MB | VHDX +{2:N2} MB" -f $medMs, $medR, $medV)
    return [ordered]@{
        median_elapsed_ms      = $medMs
        median_r_used_delta_mb = $medR
        median_vhdx_delta_mb   = $medV
        runs                   = $runRecords
    }
}

# 1. Robocopy default (/E /R:0 /W:0 /XJ)
$results.benchmarks["robocopy_default"] = Run-Benchmark -Name "Robocopy Default (/E /R:0 /W:0 /XJ)" -DestBase "$normalDir\robo_default" -Action {
    param($s, $d)
    $null = & robocopy $s $d /E /R:0 /W:0 /XJ /NFL /NDL /NJH /NJS /NC /NS /NP
    return @{ exit_code = $LASTEXITCODE }
}

# Clean robo_default last run before next test
Remove-Item "$normalDir\robo_default" -Recurse -Force -ErrorAction SilentlyContinue

# 2. Robocopy MT:8 (/E /R:0 /W:0 /XJ /MT:8)
$results.benchmarks["robocopy_mt8"] = Run-Benchmark -Name "Robocopy Multi-Thread (/E /R:0 /W:0 /XJ /MT:8)" -DestBase "$normalDir\robo_mt8" -Action {
    param($s, $d)
    $null = & robocopy $s $d /E /R:0 /W:0 /XJ /MT:8 /NFL /NDL /NJH /NJS /NC /NS /NP
    return @{ exit_code = $LASTEXITCODE }
}
Remove-Item "$normalDir\robo_mt8" -Recurse -Force -ErrorAction SilentlyContinue

# 3. Direct Win32 Block Cloning API (refs-clone --threads 1)
$results.benchmarks["api_block_clone_t1"] = Run-Benchmark -Name "Win32 FSCTL_DUPLICATE_EXTENTS_TO_FILE (1 thread)" -DestBase "$cowDir\api_t1" -Action {
    param($s, $d)
    $json = & $refsCloneExe $s $d --threads 1
    return ($json | ConvertFrom-Json)
}
Remove-Item "$cowDir\api_t1" -Recurse -Force -ErrorAction SilentlyContinue

# 4. Direct Win32 Block Cloning API (refs-clone --threads 8)
$results.benchmarks["api_block_clone_t8"] = Run-Benchmark -Name "Win32 FSCTL_DUPLICATE_EXTENTS_TO_FILE (8 threads)" -DestBase "$cowDir\api_t8" -Action {
    param($s, $d)
    $json = & $refsCloneExe $s $d --threads 8
    return ($json | ConvertFrom-Json)
}

# Verify hashes of edge cases + 1GB file on api_t8/run_3
Write-Output "`n=== SHA256 Integrity Verification (api_t8/run_3 vs base) ==="
$verifyList = @(
    "large_1gb.bin",
    "edge_cases\empty_0b.bin",
    "edge_cases\tiny_1b.bin",
    "edge_cases\unaligned_4095b.bin",
    "edge_cases\aligned_4096b.bin",
    "edge_cases\unaligned_4097b.bin",
    "edge_cases\unaligned_123456b.bin",
    "edge_cases\unaligned_5mb_plus_777.bin",
    "medium_bins\artifact_00.rlib",
    "small_files\pkg_00\file_000.dat"
)
$allMatch = $true
$hashResults = @()
foreach ($rel in $verifyList) {
    $hSrc = (Get-FileHash (Join-Path $baseDir $rel) -Algorithm SHA256).Hash
    $hDst = (Get-FileHash (Join-Path "$cowDir\api_t8\run_3" $rel) -Algorithm SHA256).Hash
    $match = ($hSrc -eq $hDst)
    if (-not $match) { $allMatch = $false }
    $hashResults += [ordered]@{ file = $rel; match = $match; sha256 = $hSrc }
    Write-Output ("  {0}: match={1}" -f $rel, $match)
}
$results["integrity_all_match"] = $allMatch
$results["integrity_samples"] = $hashResults

# Clean up cow run_3 to keep disk tidy
Remove-Item "$cowDir\api_t8" -Recurse -Force -ErrorAction SilentlyContinue

$results | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\phase2.json" -Encoding UTF8
Write-Output "`nSaved Phase 2 results to $resultsDir\phase2.json"
