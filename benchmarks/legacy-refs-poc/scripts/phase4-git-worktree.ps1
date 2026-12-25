$ErrorActionPreference = "Stop"

$p4Root = "R:\refs-poc\phase4"
$origRepo = "D:\WorkSpace\YuG\nsh\yug-git"
$refsCloneExe = "R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe"
$resultsDir = "R:\refs-poc\results"

if (Test-Path $p4Root) { Remove-Item $p4Root -Recurse -Force }
New-Item -ItemType Directory -Path $p4Root -Force | Out-Null

$repoBase = "$p4Root\repo-base"
$wtStd = "$p4Root\wt-standard"
$wtLw = "$p4Root\wt-lightweight"

Write-Output "=== Phase 4: Cloning YuG-Git to isolated test repo ==="
$commit = (git -C $origRepo rev-parse HEAD).Trim()
git clone --quiet $origRepo $repoBase
git -C $repoBase checkout --quiet $commit
git -C $repoBase config user.name "PoC Tester"
git -C $repoBase config user.email "poc@example.local"

# Verify base repo is clean
$baseStatus = (git -C $repoBase status --porcelain) -join "`n"
Write-Output ("Base repo HEAD={0}, clean={1}" -f $commit, [string]::IsNullOrWhiteSpace($baseStatus))

# Add simulated ignored build artifact in base (200MB in target/)
New-Item -ItemType Directory -Path "$repoBase\target\debug" -Force | Out-Null
$rng = [System.Random]::new(4001)
$buf = New-Object byte[] (4MB)
$fs = [System.IO.File]::Create("$repoBase\target\debug\sim_artifact.rlib")
try {
    for ($i = 0; $i -lt 50; $i++) { $rng.NextBytes($buf); $fs.Write($buf, 0, $buf.Length) }
} finally { $fs.Dispose() }
$baseStatusWithIgnored = (git -C $repoBase status --porcelain) -join "`n"

$results = [ordered]@{
    base_commit = $commit
    base_clean_with_ignored_target = [string]::IsNullOrWhiteSpace($baseStatusWithIgnored)
}

# --- A. Standard Worktree ---
Write-Output "`n=== A. Standard Worktree ==="
$swStd = [System.Diagnostics.Stopwatch]::StartNew()
git -C $repoBase worktree add --quiet --detach $wtStd $commit
$swStd.Stop()
$stdStatus = (git -C $wtStd status --porcelain) -join "`n"
$results["standard_worktree"] = [ordered]@{
    create_ms = [math]::Round($swStd.Elapsed.TotalMilliseconds, 2)
    status_clean = [string]::IsNullOrWhiteSpace($stdStatus)
    has_ignored_target = Test-Path "$wtStd\target\debug\sim_artifact.rlib"
    git_file_content = (Get-Content "$wtStd\.git" -Raw).Trim()
}

# --- B. Lightweight Worktree ---
Write-Output "`n=== B. Lightweight Worktree ==="
$swLwTotal = [System.Diagnostics.Stopwatch]::StartNew()

$swStep1 = [System.Diagnostics.Stopwatch]::StartNew()
git -C $repoBase worktree add --quiet --no-checkout --detach $wtLw $commit
$swStep1.Stop()

$gitFileBefore = (Get-Content "$wtLw\.git" -Raw).Trim()

$swStep2 = [System.Diagnostics.Stopwatch]::StartNew()
$cloneStats = (& $refsCloneExe $repoBase $wtLw --threads 8 --exclude .git) | ConvertFrom-Json
$swStep2.Stop()

$gitFileAfter = (Get-Content "$wtLw\.git" -Raw).Trim()

$swStep3 = [System.Diagnostics.Stopwatch]::StartNew()
git -C $wtLw read-tree HEAD
$swStep3.Stop()

$swLwTotal.Stop()

# Measure first git status (check if stat-dirty causes full re-hash or fast)
$swStatus1 = [System.Diagnostics.Stopwatch]::StartNew()
$lwStatus1 = (git -C $wtLw status --porcelain) -join "`n"
$swStatus1.Stop()

$swStatus2 = [System.Diagnostics.Stopwatch]::StartNew()
$lwStatus2 = (git -C $wtLw status --porcelain) -join "`n"
$swStatus2.Stop()

$lwDiff = (git -C $wtLw diff) -join "`n"

$results["lightweight_worktree"] = [ordered]@{
    total_create_ms       = [math]::Round($swLwTotal.Elapsed.TotalMilliseconds, 2)
    worktree_add_ms       = [math]::Round($swStep1.Elapsed.TotalMilliseconds, 2)
    refs_clone_ms         = [math]::Round($swStep2.Elapsed.TotalMilliseconds, 2)
    read_tree_ms          = [math]::Round($swStep3.Elapsed.TotalMilliseconds, 2)
    first_git_status_ms   = [math]::Round($swStatus1.Elapsed.TotalMilliseconds, 2)
    second_git_status_ms  = [math]::Round($swStatus2.Elapsed.TotalMilliseconds, 2)
    git_file_preserved    = ($gitFileBefore -eq $gitFileAfter)
    status_clean          = [string]::IsNullOrWhiteSpace($lwStatus1)
    diff_empty            = [string]::IsNullOrWhiteSpace($lwDiff)
    has_ignored_target    = Test-Path "$wtLw\target\debug\sim_artifact.rlib"
    clone_stats           = $cloneStats
}

# --- Git operations isolation test ---
Write-Output "`n=== Git Operations & Isolation Verification ==="
# In wtLw: create branch, edit tracked file, git add, git commit
git -C $wtLw switch -c poc-lw-branch --quiet
Add-Content "$wtLw\README_POC_LW.txt" "lightweight commit test"
Add-Content "$wtLw\package.json" "`n"
$lwDiffBeforeStage = (git -C $wtLw diff --stat) -join "`n"
git -C $wtLw add README_POC_LW.txt package.json
git -C $wtLw commit -m "poc: lightweight worktree commit" --quiet
$lwHead = (git -C $wtLw rev-parse HEAD).Trim()

# In wtStd: create different branch, edit different file, git commit
git -C $wtStd switch -c poc-std-branch --quiet
Add-Content "$wtStd\README_POC_STD.txt" "standard commit test"
git -C $wtStd add README_POC_STD.txt
git -C $wtStd commit -m "poc: standard worktree commit" --quiet
$stdHead = (git -C $wtStd rev-parse HEAD).Trim()

$baseHeadNow = (git -C $repoBase rev-parse HEAD).Trim()
$wtListBeforeRemove = (git -C $repoBase worktree list) -join "`n"

# Switch back & test worktree remove
git -C $wtLw switch --detach $commit --quiet
$lwSwitchedBackClean = [string]::IsNullOrWhiteSpace(((git -C $wtLw status --porcelain) -join "`n"))

git -C $repoBase worktree remove $wtLw
git -C $repoBase worktree remove $wtStd
$wtListAfterRemove = (git -C $repoBase worktree list) -join "`n"

$results["git_operations"] = [ordered]@{
    lw_diff_detected       = -not [string]::IsNullOrWhiteSpace($lwDiffBeforeStage)
    heads_distinct         = ($lwHead -ne $stdHead) -and ($lwHead -ne $baseHeadNow) -and ($stdHead -ne $baseHeadNow)
    base_unaffected        = ($baseHeadNow -eq $commit) -and (-not (Test-Path "$repoBase\README_POC_LW.txt")) -and (-not (Test-Path "$repoBase\README_POC_STD.txt"))
    lw_switch_back_clean   = $lwSwitchedBackClean
    worktree_list_before   = $wtListBeforeRemove
    worktree_list_after    = $wtListAfterRemove
    worktree_removed_clean = (-not (Test-Path $wtLw)) -and (-not (Test-Path $wtStd))
}

# --- Edge Cases Mini Repo ---
Write-Output "`n=== Edge Cases Verification (Different Commit, Dirty Base, Symlink/Junction, CRLF) ==="
$edgeRoot = "$p4Root\edge-repo"
New-Item -ItemType Directory -Path $edgeRoot -Force | Out-Null
git -C $edgeRoot init --quiet -b main
git -C $edgeRoot config user.name "PoC"
git -C $edgeRoot config user.email "poc@local"
git -C $edgeRoot config core.autocrlf true

Set-Content "$edgeRoot\file.txt" "version 1`r`nline 2" -NoNewline
Set-Content "$edgeRoot\.gitignore" "build_out/`n"
git -C $edgeRoot add .
git -C $edgeRoot commit -m "c1" --quiet
$c1 = (git -C $edgeRoot rev-parse HEAD).Trim()

Set-Content "$edgeRoot\file.txt" "version 2`r`nline 2`r`nline 3" -NoNewline
Set-Content "$edgeRoot\only_in_c2.txt" "added in c2"
git -C $edgeRoot add .
git -C $edgeRoot commit -m "c2" --quiet
$c2 = (git -C $edgeRoot rev-parse HEAD).Trim()

# Create ignored build_out/ and a junction inside base
New-Item -ItemType Directory -Path "$edgeRoot\build_out", "$edgeRoot\junc_target" -Force | Out-Null
Set-Content "$edgeRoot\build_out\cached.o" "object bytes"
Set-Content "$edgeRoot\junc_target\inside.txt" "target file"
New-Item -ItemType Junction -Path "$edgeRoot\link_dir" -Target "$edgeRoot\junc_target" | Out-Null

# Edge 1: Base is at c2, create lightweight worktree targeting DIFFERENT commit c1
$wtDiffCommit = "$p4Root\edge-wt-c1"
git -C $edgeRoot worktree add --quiet --no-checkout --detach $wtDiffCommit $c1
$edgeClone1 = (& $refsCloneExe $edgeRoot $wtDiffCommit --threads 2 --exclude .git) | ConvertFrom-Json
git -C $wtDiffCommit read-tree HEAD
$statusNaiveDiffCommit = (git -C $wtDiffCommit status --porcelain) -join "`n"

# Fix strategy for different commit: checkout-index / restore tracked files + remove extra tracked files from c2, while keeping ignored build_out
git -C $wtDiffCommit reset --hard HEAD --quiet
$statusAfterReset = (git -C $wtDiffCommit status --porcelain) -join "`n"
$ignoredSurvivedReset = Test-Path "$wtDiffCommit\build_out\cached.o"
$onlyInC2LeftAsUntracked = Test-Path "$wtDiffCommit\only_in_c2.txt"

# Edge 2: Dirty base (uncommitted tracked edit + untracked file)
Add-Content "$edgeRoot\file.txt" "`ndirty uncommitted line"
Set-Content "$edgeRoot\untracked_temp.txt" "untracked in base"
$wtDirty = "$p4Root\edge-wt-dirty"
git -C $edgeRoot worktree add --quiet --no-checkout --detach $wtDirty $c2
$null = & $refsCloneExe $edgeRoot $wtDirty --threads 2 --exclude .git
git -C $wtDirty read-tree HEAD
$statusFromDirtyBase = (git -C $wtDirty status --porcelain) -join "`n"

$results["edge_cases"] = [ordered]@{
    reparse_junction_skipped_by_clone = $edgeClone1.skipped_reparse
    different_commit_naive_status     = $statusNaiveDiffCommit
    different_commit_after_reset      = $statusAfterReset
    different_commit_only_in_c2_left  = $onlyInC2LeftAsUntracked
    ignored_build_out_survived_reset  = $ignoredSurvivedReset
    dirty_base_inherited_status       = $statusFromDirtyBase
}

# Clean up edge worktrees
git -C $edgeRoot worktree remove --force $wtDiffCommit
git -C $edgeRoot worktree remove --force $wtDirty

$results | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\phase4.json" -Encoding UTF8
Write-Output "`n=== Phase 4 Results ==="
$results | ConvertTo-Json -Depth 6 | Write-Output
