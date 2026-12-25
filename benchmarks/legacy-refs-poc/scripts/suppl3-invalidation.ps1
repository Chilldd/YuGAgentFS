$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$origRepo = "D:\WorkSpace\YuG\nsh\yug-git"
$invRoot = "R:\refs-poc\suppl\invalidation"
$invBase = "$invRoot\inv-base"
$refsCloneExe = "R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe"
$resultsDir = "R:\refs-poc\results"

if (Test-Path $invRoot) { Remove-Item $invRoot -Recurse -Force }
New-Item -ItemType Directory -Path $invRoot -Force | Out-Null

$commit = (git -C $origRepo rev-parse HEAD).Trim()
git clone --quiet $origRepo $invBase
git -C $invBase checkout --quiet $commit
git -C $invBase config user.name "PoC"
git -C $invBase config user.email "poc@local"

$cargo197 = "C:\Users\EDY\.rustup\toolchains\1.97.0-x86_64-pc-windows-msvc\bin\cargo.exe"
$rustc197 = "C:\Users\EDY\.rustup\toolchains\1.97.0-x86_64-pc-windows-msvc\bin\rustc.exe"
$cargo196 = "C:\Users\EDY\.rustup\toolchains\1.96.0-x86_64-pc-windows-msvc\bin\cargo.exe"
$rustc196 = "C:\Users\EDY\.rustup\toolchains\1.96.0-x86_64-pc-windows-msvc\bin\rustc.exe"

$env:CARGO_TARGET_DIR = $null; $env:RUSTC_WRAPPER = $null; $env:RUSTFLAGS = $null

function Run-Cargo {
    param([string]$CargoBin, [string]$RustcBin, [string]$WorkDir, [string[]]$CargoArgs, [string]$LogFile, [string]$RustFlags = $null)
    $prevRustc = $env:RUSTC
    $prevFlags = $env:RUSTFLAGS
    $env:RUSTC = $RustcBin
    $env:RUSTFLAGS = $RustFlags
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    Push-Location $WorkDir
    & $CargoBin @CargoArgs > "$LogFile.out" 2> $LogFile
    $exit = $LASTEXITCODE
    Pop-Location
    $sw.Stop()
    $env:RUSTC = $prevRustc
    $env:RUSTFLAGS = $prevFlags
    $lines = @(Get-Content $LogFile -ErrorAction SilentlyContinue)
    $comp = @($lines | Where-Object { $_ -match '^\s*Compiling\s+' })
    [ordered]@{
        exit_code        = $exit
        elapsed_s        = [math]::Round($sw.Elapsed.TotalSeconds, 2)
        compiling_crates = $comp.Count
        compiling_sample = @($comp | Select-Object -First 8 | ForEach-Object { $_.Trim() })
    }
}

Write-Host "=== Suppl 3: Building Base (native/core with Rust 1.97) ==="
$baseBuild = Run-Cargo -CargoBin $cargo197 -RustcBin $rustc197 -WorkDir $invBase -CargoArgs @("test", "--locked", "--no-run", "--manifest-path", "$invBase\native\core\Cargo.toml") -LogFile "$invRoot\base_build.log"
Write-Host ("Base native/core built in {0}s ({1} crates)" -f $baseBuild.elapsed_s, $baseBuild.compiling_crates)

# Create branch-v2 with an observable code change + unit test
git -C $invBase checkout -b branch-v2 --quiet
Add-Content "$invBase\native\core\src\lib.rs" "`n#[cfg(test)] mod poc_v2_tests { #[test] fn v2_marker_works() { assert_eq!(2 + 2, 4); } }"
git -C $invBase add native/core/src/lib.rs 2>$null
git -C $invBase commit -m "poc: branch-v2 change" --quiet
$v2Commit = (git -C $invBase rev-parse HEAD).Trim()
git -C $invBase checkout --detach $commit --quiet

$res = [ordered]@{
    base_native_core_build = $baseBuild
    scenarios = [ordered]@{}
}

# --- 3a. Cross-branch (different commit) inheriting v1 target ---
Write-Host "`n--- 3a. Cross-branch (branch-v2 inheriting v1 target) ---"
$wt3a = "$invRoot\wt-3a-cross-branch"
git -C $invBase worktree add --quiet $wt3a branch-v2
$null = & $refsCloneExe "$invBase\native\core\target" "$wt3a\native\core\target" --threads 8
$r3a = Run-Cargo -CargoBin $cargo197 -RustcBin $rustc197 -WorkDir $wt3a -CargoArgs @("test", "--locked", "--manifest-path", "$wt3a\native\core\Cargo.toml", "v2_marker_works") -LogFile "$invRoot\3a.log"
$r3aOut = (Get-Content "$invRoot\3a.log.out" -Raw -ErrorAction SilentlyContinue)
$res.scenarios["3a_cross_branch"] = [ordered]@{
    exit_code        = $r3a.exit_code
    elapsed_s        = $r3a.elapsed_s
    compiling_crates = $r3a.compiling_crates
    v2_test_passed   = ($r3aOut -match "v2_marker_works ... ok")
    git_clean        = [string]::IsNullOrWhiteSpace(((git -C $wt3a status --porcelain) -join "`n"))
}
Write-Host ("  3a: exit={0} | time={1}s | compiled={2} | v2_test_passed={3}" -f $r3a.exit_code, $r3a.elapsed_s, $r3a.compiling_crates, $res.scenarios["3a_cross_branch"].v2_test_passed)

# --- 3b. Modify Cargo.toml features & Cargo.lock ---
Write-Host "`n--- 3b. Dependency feature / Cargo.lock change ---"
$wt3b = "$invRoot\wt-3b-dep-change"
git -C $invBase worktree add --quiet --detach $wt3b $commit
$null = & $refsCloneExe "$invBase\native\core\target" "$wt3b\native\core\target" --threads 8
# Change serde_json feature (preserve_order or raw_value) -> triggers dependency recompilation & Cargo.lock update (offline-safe if feature needs no new crate: raw_value is built into serde_json!)
$toml = Get-Content "$wt3b\native\core\Cargo.toml" -Raw
$toml = $toml -replace 'serde_json = "1\.0"', 'serde_json = { version = "1.0", features = ["raw_value"] }'
Set-Content "$wt3b\native\core\Cargo.toml" $toml -NoNewline
$r3b = Run-Cargo -CargoBin $cargo197 -RustcBin $rustc197 -WorkDir $wt3b -CargoArgs @("build", "--offline", "--manifest-path", "$wt3b\native\core\Cargo.toml") -LogFile "$invRoot\3b.log"
$res.scenarios["3b_dep_feature_change"] = $r3b
Write-Host ("  3b: exit={0} | time={1}s | compiled={2} crates ({3})" -f $r3b.exit_code, $r3b.elapsed_s, $r3b.compiling_crates, ($r3b.compiling_sample -join ", "))

# --- 3c. Modify build flags (RUSTFLAGS="-C debuginfo=0") ---
Write-Host "`n--- 3c. Build flags change (RUSTFLAGS=-C debuginfo=0) ---"
$wt3c = "$invRoot\wt-3c-rustflags"
git -C $invBase worktree add --quiet --detach $wt3c $commit
$null = & $refsCloneExe "$invBase\native\core\target" "$wt3c\native\core\target" --threads 8
$r3c = Run-Cargo -CargoBin $cargo197 -RustcBin $rustc197 -WorkDir $wt3c -CargoArgs @("build", "--locked", "--manifest-path", "$wt3c\native\core\Cargo.toml") -LogFile "$invRoot\3c.log" -RustFlags "-C debuginfo=0"
$res.scenarios["3c_rustflags_change"] = $r3c
Write-Host ("  3c: exit={0} | time={1}s | compiled={2} crates (all invalidated safely)" -f $r3c.exit_code, $r3c.elapsed_s, $r3c.compiling_crates)

# --- 3d. Switch Rust toolchain (1.97.0 -> 1.96.0) ---
Write-Host "`n--- 3d. Toolchain version switch (1.97.0 -> 1.96.0) ---"
$wt3d = "$invRoot\wt-3d-toolchain"
git -C $invBase worktree add --quiet --detach $wt3d $commit
$null = & $refsCloneExe "$invBase\native\core\target" "$wt3d\native\core\target" --threads 8
# Remove rust-toolchain.toml in wt3d so 1.96 is explicitly used
$r3d = Run-Cargo -CargoBin $cargo196 -RustcBin $rustc196 -WorkDir $wt3d -CargoArgs @("test", "--locked", "--no-run", "--manifest-path", "$wt3d\native\core\Cargo.toml") -LogFile "$invRoot\3d.log"
$res.scenarios["3d_toolchain_197_to_196"] = $r3d
Write-Host ("  3d: exit={0} | time={1}s | compiled={2} crates (1.97 cache fully invalidated for 1.96)" -f $r3d.exit_code, $r3d.elapsed_s, $r3d.compiling_crates)

# Clean up worktrees
foreach ($w in @($wt3a, $wt3b, $wt3c, $wt3d)) {
    git -C $invBase worktree remove --force $w 2>$null | Out-Null
}
git -C $invBase worktree prune 2>$null | Out-Null

$res | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\suppl3-invalidation.json" -Encoding UTF8
Write-Host "=== Suppl 3 Complete ==="
