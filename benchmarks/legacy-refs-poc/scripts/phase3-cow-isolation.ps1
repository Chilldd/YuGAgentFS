$ErrorActionPreference = "Stop"

$p3Root = "R:\refs-poc\phase3"
$refsCloneExe = "R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe"
$resultsDir = "R:\refs-poc\results"

if (Test-Path $p3Root) { Remove-Item $p3Root -Recurse -Force }
New-Item -ItemType Directory -Path "$p3Root\base" -Force | Out-Null

function Get-RFreeMB {
    Start-Sleep -Seconds 3
    return [math]::Round((Get-Volume -DriveLetter R).SizeRemaining / 1MB, 2)
}

function Write-Rand([string]$p, [int64]$len, [int]$seed) {
    $rng = [System.Random]::new($seed)
    $fs = [System.IO.File]::Create($p)
    try {
        $buf = New-Object byte[] ([int][Math]::Min(4MB, $len))
        [int64]$rem = $len
        while ($rem -gt 0) {
            $n = [int][Math]::Min($buf.Length, $rem)
            $rng.NextBytes($buf)
            $fs.Write($buf, 0, $n)
            $rem -= $n
        }
    } finally { $fs.Dispose() }
}

function Sha256([string]$p) {
    return (Get-FileHash $p -Algorithm SHA256).Hash
}

Write-Output "=== Phase 3: Creating Base Workspace ==="
$base = "$p3Root\base"
Write-Rand "$base\blob_100mb.bin" (100MB) 5001
Write-Rand "$base\to_truncate.bin" (10MB) 5002
Set-Content "$base\app.rs" "fn main() { println!(`"base v1`"); }" -Encoding UTF8
Set-Content "$base\config.json" '{"env":"base","version":1}' -Encoding UTF8
Set-Content "$base\to_delete.txt" "will be deleted by agent c" -Encoding UTF8
Set-Content "$base\to_rename.txt" "will be renamed by agent b" -Encoding UTF8
Set-Content "$base\atomic_target.txt" "original atomic content" -Encoding UTF8

$origHashes = [ordered]@{
    blob_100mb    = Sha256 "$base\blob_100mb.bin"
    to_truncate   = Sha256 "$base\to_truncate.bin"
    app_rs        = Sha256 "$base\app.rs"
    config_json   = Sha256 "$base\config.json"
    to_delete     = Sha256 "$base\to_delete.txt"
    to_rename     = Sha256 "$base\to_rename.txt"
    atomic_target = Sha256 "$base\atomic_target.txt"
}

$freeBeforeClones = Get-RFreeMB
$a = "$p3Root\agent-a"
$b = "$p3Root\agent-b"
$c = "$p3Root\agent-c"

$cloneA = (& $refsCloneExe $base $a --threads 4) | ConvertFrom-Json
$cloneB = (& $refsCloneExe $base $b --threads 4) | ConvertFrom-Json
$cloneC = (& $refsCloneExe $base $c --threads 4) | ConvertFrom-Json
$freeAfter3Clones = Get-RFreeMB
$delta3ClonesMB = [math]::Round($freeBeforeClones - $freeAfter3Clones, 2)
Write-Output ("3 clones of ~110MB base (330MB logical): R: used delta = {0} MB" -f $delta3ClonesMB)

$checks = [ordered]@{}

# 1. Agent A modifies a few bytes in blob_100mb.bin, edits app.rs, adds agent_a_new.txt
$fsA = [System.IO.File]::Open("$a\blob_100mb.bin", [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite)
try {
    $fsA.Seek(4096, [System.IO.SeekOrigin]::Begin) | Out-Null
    $patch = [System.Text.Encoding]::ASCII.GetBytes("AGENT_A_PATCHED!")
    $fsA.Write($patch, 0, $patch.Length)
} finally { $fsA.Dispose() }
Set-Content "$a\app.rs" "fn main() { println!(`"agent A modified`"); }" -Encoding UTF8
Set-Content "$a\agent_a_new.txt" "created by agent A" -Encoding UTF8

$freeAfterPartialEdit = Get-RFreeMB
$checks["agent_a_partial_write_isolation"] = [ordered]@{
    a_blob_changed       = (Sha256 "$a\blob_100mb.bin") -ne $origHashes.blob_100mb
    base_blob_unchanged  = (Sha256 "$base\blob_100mb.bin") -eq $origHashes.blob_100mb
    b_blob_unchanged     = (Sha256 "$b\blob_100mb.bin") -eq $origHashes.blob_100mb
    c_blob_unchanged     = (Sha256 "$c\blob_100mb.bin") -eq $origHashes.blob_100mb
    b_app_unchanged      = (Sha256 "$b\app.rs") -eq $origHashes.app_rs
    new_file_only_in_a   = (Test-Path "$a\agent_a_new.txt") -and (-not (Test-Path "$base\agent_a_new.txt")) -and (-not (Test-Path "$b\agent_a_new.txt"))
    partial_edit_delta_mb = [math]::Round($freeAfter3Clones - $freeAfterPartialEdit, 2)
}

# 2. Agent B overwrites entire 100MB blob, renames file, truncates 10MB->128KB, atomic-replaces file
Write-Rand "$b\blob_100mb.bin" (100MB) 9999
Rename-Item "$b\to_rename.txt" "renamed_by_b.txt"
$fsT = [System.IO.File]::Open("$b\to_truncate.bin", [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite)
try { $fsT.SetLength(128KB) } finally { $fsT.Dispose() }
# Atomic replace via temp file + Move-Item -Force
Set-Content "$b\atomic_target.txt.tmp" "atomically replaced by agent B" -Encoding UTF8
Move-Item "$b\atomic_target.txt.tmp" "$b\atomic_target.txt" -Force

$freeAfterBOverwrite = Get-RFreeMB
$bOverwriteDeltaMB = [math]::Round($freeAfterPartialEdit - $freeAfterBOverwrite, 2)
$checks["agent_b_overwrite_rename_truncate_atomic"] = [ordered]@{
    b_blob_changed          = (Sha256 "$b\blob_100mb.bin") -ne $origHashes.blob_100mb
    base_blob_unchanged     = (Sha256 "$base\blob_100mb.bin") -eq $origHashes.blob_100mb
    c_blob_unchanged        = (Sha256 "$c\blob_100mb.bin") -eq $origHashes.blob_100mb
    b_overwrite_delta_mb    = $bOverwriteDeltaMB
    rename_isolated         = (Test-Path "$b\renamed_by_b.txt") -and (-not (Test-Path "$b\to_rename.txt")) -and (Test-Path "$base\to_rename.txt") -and (Test-Path "$a\to_rename.txt")
    truncate_isolated       = ((Get-Item "$b\to_truncate.bin").Length -eq 128KB) -and ((Get-Item "$base\to_truncate.bin").Length -eq 10MB) -and ((Sha256 "$a\to_truncate.bin") -eq $origHashes.to_truncate)
    atomic_replace_isolated = ((Get-Content "$b\atomic_target.txt" -Raw).Trim() -eq "atomically replaced by agent B") -and ((Sha256 "$base\atomic_target.txt") -eq $origHashes.atomic_target) -and ((Sha256 "$a\atomic_target.txt") -eq $origHashes.atomic_target)
}

# 3. Agent C deletes files
Remove-Item "$c\to_delete.txt" -Force
Remove-Item "$c\blob_100mb.bin" -Force
$checks["agent_c_delete_isolation"] = [ordered]@{
    c_deleted             = (-not (Test-Path "$c\to_delete.txt")) -and (-not (Test-Path "$c\blob_100mb.bin"))
    base_intact           = (Test-Path "$base\to_delete.txt") -and ((Sha256 "$base\blob_100mb.bin") -eq $origHashes.blob_100mb)
    a_intact              = (Test-Path "$a\to_delete.txt") -and (Test-Path "$a\blob_100mb.bin")
    b_intact              = (Test-Path "$b\to_delete.txt") -and (Test-Path "$b\blob_100mb.bin")
}

# 4. Base modifies app.rs and config.json
Set-Content "$base\app.rs" "fn main() { println!(`"base v2 mutated`"); }" -Encoding UTF8
Set-Content "$base\config.json" '{"env":"base","version":2}' -Encoding UTF8
$checks["base_mutation_isolation"] = [ordered]@{
    b_app_still_v1    = (Sha256 "$b\app.rs") -eq $origHashes.app_rs
    c_app_still_v1    = (Sha256 "$c\app.rs") -eq $origHashes.app_rs
    a_config_still_v1 = (Sha256 "$a\config.json") -eq $origHashes.config_json
    b_config_still_v1 = (Sha256 "$b\config.json") -eq $origHashes.config_json
    c_config_still_v1 = (Sha256 "$c\config.json") -eq $origHashes.config_json
}

# 5. Concurrent writes across A, B, C
$jobs = @("agent-a", "agent-b", "agent-c") | ForEach-Object {
    $ws = "$p3Root\$_"
    $tag = $_
    Start-Job -ScriptBlock {
        param($w, $t)
        for ($i = 1; $i -le 50; $i++) {
            Set-Content "$w\concurrent_$i.txt" "written by $t iter $i" -Encoding UTF8
        }
        # Also mutate a shared-origin cloned file (config.json) concurrently
        Add-Content "$w\config.json" "`n// touched by $t"
    } -ArgumentList $ws, $tag
}
$jobs | Wait-Job | Out-Null
$jobs | Remove-Job
$checks["concurrent_writes"] = [ordered]@{
    a_files_ok  = ((Get-ChildItem "$a\concurrent_*.txt").Count -eq 50) -and ((Get-Content "$a\config.json" -Raw) -match "touched by agent-a") -and (-not ((Get-Content "$a\config.json" -Raw) -match "touched by agent-b"))
    b_files_ok  = ((Get-ChildItem "$b\concurrent_*.txt").Count -eq 50) -and ((Get-Content "$b\config.json" -Raw) -match "touched by agent-b") -and (-not ((Get-Content "$b\config.json" -Raw) -match "touched by agent-c"))
    c_files_ok  = ((Get-ChildItem "$c\concurrent_*.txt").Count -eq 50) -and ((Get-Content "$c\config.json" -Raw) -match "touched by agent-c") -and (-not ((Get-Content "$c\config.json" -Raw) -match "touched by agent-a"))
}

# 6. Delete Base completely and verify A, B, C remain readable and intact
$aBlobHashBeforeDel = Sha256 "$a\blob_100mb.bin"
$bBlobHashBeforeDel = Sha256 "$b\blob_100mb.bin"
Remove-Item $base -Recurse -Force
$checks["delete_base_clones_survive"] = [ordered]@{
    base_deleted            = -not (Test-Path $base)
    a_blob_readable_intact  = (Sha256 "$a\blob_100mb.bin") -eq $aBlobHashBeforeDel
    b_blob_readable_intact  = (Sha256 "$b\blob_100mb.bin") -eq $bBlobHashBeforeDel
    a_truncate_still_orig   = (Sha256 "$a\to_truncate.bin") -eq $origHashes.to_truncate
    c_truncate_still_orig   = (Sha256 "$c\to_truncate.bin") -eq $origHashes.to_truncate
    c_app_still_orig        = (Sha256 "$c\app.rs") -eq $origHashes.app_rs
}

$summary = [ordered]@{
    delta_3_clones_of_110mb_mb = $delta3ClonesMB
    clone_stats = [ordered]@{ a = $cloneA; b = $cloneB; c = $cloneC }
    checks = $checks
}
$summary | ConvertTo-Json -Depth 10 | Set-Content "$resultsDir\phase3.json" -Encoding UTF8
Write-Output "=== Phase 3 Completed ==="
$summary | ConvertTo-Json -Depth 6 | Write-Output
