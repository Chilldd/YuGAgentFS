$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$baseRepo = "R:\refs-poc\phase5-official\repo-base"
$churnRoot = "R:\refs-poc\suppl\churn"
$refsCloneExe = "R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe"
$resultsDir = "R:\refs-poc\results"
$vhdxPath = "D:\Temp\refs-poc-devdrive.vhdx"

$cargo197 = "C:\Users\EDY\.rustup\toolchains\1.97.0-x86_64-pc-windows-msvc\bin\cargo.exe"
$rustc197 = "C:\Users\EDY\.rustup\toolchains\1.97.0-x86_64-pc-windows-msvc\bin\rustc.exe"
$env:CARGO_TARGET_DIR = $null; $env:RUSTC_WRAPPER = $null; $env:RUSTFLAGS = $null; $env:RUSTC = $rustc197

if (Test-Path $churnRoot) { Remove-Item $churnRoot -Recurse -Force }
New-Item -ItemType Directory -Path $churnRoot -Force | Out-Null

$commit = (git -C $baseRepo rev-parse HEAD).Trim()

function Get-Snap([int]$waitSec = 2) {
    Start-Sleep -Seconds $waitSec
    [PSCustomObject]@{
        RFreeMB = [math]::Round((Get-Volume -DriveLetter R).SizeRemaining / 1MB, 2)
        DFreeGB = [math]::Round((Get-Volume -DriveLetter D).SizeRemaining / 1GB, 2)
        VhdxMB  = [math]::Round((Get-Item $vhdxPath).Length / 1MB, 2)
    }
}

$totalCycles = 15
$startSnap = Get-Snap 3
Write-Host ("=== Suppl 6: {0}-Cycle Create -> Edit -> Build -> Delete Churn Test ===" -f $totalCycles)
Write-Host ("Start: R: free={0:N2} MB | VHDX={1:N2} MB | D: free={2:N2} GB" -f $startSnap.RFreeMB, $startSnap.VhdxMB, $startSnap.DFreeGB)

$cycles = @()
for ($i = 1; $i -le $totalCycles; $i++) {
    $wt = Join-Path $churnRoot ("wt-cycle-$i")
    $swCreate = [System.Diagnostics.Stopwatch]::StartNew()
    git -C $baseRepo worktree add --quiet --detach $wt $commit
    $null = & $refsCloneExe "$baseRepo\ext\yug-git-native\target" "$wt\ext\yug-git-native\target" --threads 8
    $swCreate.Stop()

    # Edit source uniquely so COW & incremental build actually write artifacts
    Add-Content "$wt\native\core\src\lib.rs" "`n#[allow(dead_code)] const CHURN_CYCLE_$i`: usize = $i;"

    $swBuild = [System.Diagnostics.Stopwatch]::StartNew()
    Push-Location $wt
    & $cargo197 build --locked --manifest-path "$wt\ext\yug-git-native\Cargo.toml" > "$churnRoot\c$i.out" 2> "$churnRoot\c$i.err"
    $buildExit = $LASTEXITCODE
    Pop-Location
    $swBuild.Stop()

    $swDel = [System.Diagnostics.Stopwatch]::StartNew()
    git -C $baseRepo worktree remove --force $wt 2>$null | Out-Null
    git -C $baseRepo worktree prune 2>$null | Out-Null
    $swDel.Stop()

    $snap = Get-Snap 2
    $rec = [ordered]@{
        cycle         = $i
        build_exit    = $buildExit
        create_ms     = [math]::Round($swCreate.Elapsed.TotalMilliseconds, 2)
        build_s       = [math]::Round($swBuild.Elapsed.TotalSeconds, 2)
        delete_ms     = [math]::Round($swDel.Elapsed.TotalMilliseconds, 2)
        r_free_mb     = $snap.RFreeMB
        r_drift_mb    = [math]::Round($startSnap.RFreeMB - $snap.RFreeMB, 2)
        vhdx_mb       = $snap.VhdxMB
        vhdx_growth_mb = [math]::Round($snap.VhdxMB - $startSnap.VhdxMB, 2)
        d_free_gb     = $snap.DFreeGB
    }
    $cycles += $rec
    Write-Host ("  Cycle {0,2}: create={1,6:N0}ms | build={2,5:N2}s (exit={3}) | del={4,5:N0}ms | R: drift={5,7:N2}MB | VHDX=+{6,6:N0}MB" -f $i, $rec.create_ms, $rec.build_s, $buildExit, $rec.delete_ms, $rec.r_drift_mb, $rec.vhdx_growth_mb)
}

# Wait 6s at the very end to see settled ReFS space after async GC
$endSnap = Get-Snap 6
$summary = [ordered]@{
    total_cycles         = $totalCycles
    start_r_free_mb      = $startSnap.RFreeMB
    end_r_free_settled_mb = $endSnap.RFreeMB
    net_r_drift_mb       = [math]::Round($startSnap.RFreeMB - $endSnap.RFreeMB, 2)
    start_vhdx_mb        = $startSnap.VhdxMB
    end_vhdx_mb          = $endSnap.VhdxMB
    total_vhdx_growth_mb = [math]::Round($endSnap.VhdxMB - $startSnap.VhdxMB, 2)
    first3_avg_create_ms = [math]::Round((($cycles[0..2] | Measure-Object create_ms -Average).Average), 2)
    last3_avg_create_ms  = [math]::Round((($cycles[12..14] | Measure-Object create_ms -Average).Average), 2)
    first3_avg_build_s   = [math]::Round((($cycles[0..2] | Measure-Object build_s -Average).Average), 2)
    last3_avg_build_s    = [math]::Round((($cycles[12..14] | Measure-Object build_s -Average).Average), 2)
    cycles               = $cycles
}
$summary | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\suppl6-long-term-churn.json" -Encoding UTF8
Write-Host ("End settled: R: net drift={0:N2} MB | VHDX total growth=+{1:N2} MB" -f $summary.net_r_drift_mb, $summary.total_vhdx_growth_mb)
Write-Host "=== Suppl 6 Complete ==="
